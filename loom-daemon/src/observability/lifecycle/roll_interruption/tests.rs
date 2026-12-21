#![allow(clippy::unwrap_used)]
//! #11263: a run a planned roll ended closes as `interrupted_by_roll`; an
//! unplanned death still closes as `process_lost`.

use super::*;
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceContext};
use std::process::Command;

/// A pid that is provably gone: a child that has exited and been reaped.
fn dead_pid() -> u32 {
    let mut child = Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// A journal holding one span, started at `started_at`, whose owner and
/// supervisor are both `pid`.
fn orphan(dir: &Path, pid: u32, started_at: DateTime<Utc>) -> Journal {
    let journal = Journal::for_context(&dir.join("execution.json"));
    let context = TraceContext::root(true);
    journal
        .start(context.clone(), None, SpanName::RoleAttempt, started_at, TraceAttributes::new())
        .unwrap();
    journal.set_owner(&context, pid).unwrap();
    journal.set_supervisor(&context, pid).unwrap();
    journal
}

fn item(
    id: &str,
    pid: u32,
    disposition: &str,
    status: &str,
    reason: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "kind": "role_run", "repo": "/r", "disposition": disposition,
        "status": status, "reason": reason, "pid": pid,
        "stopped_at": Utc::now().to_rfc3339(),
    })
}

/// Write a v1 manifest whose pause began at `paused_at` to `dir/name`.
fn write_manifest(dir: &Path, name: &str, paused_at: DateTime<Utc>, items: Vec<serde_json::Value>) {
    let manifest = serde_json::json!({
        "schema_version": 1, "manifest_id": "rp-test", "phase": "paused",
        "written_by": {"version": "0.19.1"},
        "roll": {"to_version": "0.19.2", "pause_started_at": paused_at.to_rfc3339(), "max_age_secs": 900},
        "items": items,
    });
    std::fs::write(dir.join(name), manifest.to_string()).unwrap();
}

fn closed(journal: &Journal) -> Vec<crate::telemetry::trace::SpanRecord> {
    assert!(journal.active().unwrap().is_empty(), "recovery closed the journal");
    let mut spans = Vec::new();
    journal
        .drain(|s| {
            spans.push(s);
            Ok(())
        })
        .unwrap();
    spans
}

/// AC: an orphaned span whose run is in a pause manifest finishes as
/// `interrupted_by_roll` with the roll's disposition and item id, not as
/// `process_lost`, and carries no failure class.
#[cfg(unix)]
#[test]
fn an_orphan_the_roll_stopped_closes_interrupted_not_process_lost() {
    for (disposition, status, reason, expected) in [
        ("resume", "paused", None, "paused"),
        ("requeue", "requeued", Some("young-agent-reset"), "requeued"),
        ("requeue", "planned", Some("pause-budget-missed"), "budget-missed"),
    ] {
        let (work, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let pid = dead_pid();
        let opened = Utc::now() - chrono::Duration::minutes(5);
        let journal = orphan(work.path(), pid, opened);
        write_manifest(
            state.path(),
            pause_manifest::MANIFEST_FILE,
            opened + chrono::Duration::minutes(1),
            vec![item("role-judge-1", pid, disposition, status, reason)],
        );
        recover(&journal, &mut Records::at(Some(state.path().to_path_buf())));
        let spans = closed(&journal);
        assert_eq!(spans.len(), 1);
        let s = &spans[0];
        assert_eq!(s.attributes["loom.result"], RESULT, "{expected}");
        assert_eq!(s.attributes[DISPOSITION], expected);
        assert_eq!(s.attributes[ITEM_ID], "role-judge-1");
        assert_eq!(s.attributes["loom.recovered"], "true");
        assert!(!s.attributes.contains_key(role_failure::FAILURE_CLASS), "{expected}");
        assert_eq!(s.status, SpanStatus::Unset);
    }
}

/// Strict membership: no entry, an entry for another pid, a run the pause did
/// not stop (it exited first), a span opened after the pause, and an
/// unreadable manifest all leave today's `process_lost`.
#[cfg(unix)]
#[test]
fn without_a_matching_manifest_entry_an_orphan_is_still_process_lost() {
    let opened = Utc::now() - chrono::Duration::minutes(5);
    let paused_at = opened + chrono::Duration::minutes(1);
    type Setup = fn(&Path, u32, DateTime<Utc>);
    let cases: Vec<(&str, Setup)> = vec![
        ("no manifest", |_, _, _| {}),
        ("another pid", |state, pid, at| {
            write_manifest(
                state,
                pause_manifest::MANIFEST_FILE,
                at,
                vec![item("x", pid + 1, "resume", "paused", None)],
            );
        }),
        ("exited before the safe point", |state, pid, at| {
            write_manifest(
                state,
                pause_manifest::MANIFEST_FILE,
                at,
                vec![item(
                    "x",
                    pid,
                    "resume",
                    "exited",
                    Some("exited-before-safe-point"),
                )],
            );
        }),
        ("opened after the pause", |state, pid, _| {
            let before = Utc::now() - chrono::Duration::minutes(30);
            write_manifest(
                state,
                pause_manifest::MANIFEST_FILE,
                before,
                vec![item("x", pid, "resume", "paused", None)],
            );
        }),
        ("unreadable manifest", |state, _, _| {
            std::fs::write(state.join(pause_manifest::MANIFEST_FILE), "{not json").unwrap();
        }),
    ];
    for (label, setup) in cases {
        let (work, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let pid = dead_pid();
        let journal = orphan(work.path(), pid, opened);
        setup(state.path(), pid, paused_at);
        recover(&journal, &mut Records::at(Some(state.path().to_path_buf())));
        let spans = closed(&journal);
        assert_eq!(spans[0].attributes["loom.result"], "process_lost", "{label}");
        assert_eq!(spans[0].attributes[role_failure::FAILURE_CLASS], "supervisor-lost", "{label}");
        assert!(!spans[0].attributes.contains_key(DISPOSITION), "{label}");
    }
}

/// #15911: recovery is the only writer that closes a run a roll or a lost
/// daemon left open, and it never ran the run's close pass. A journal holding
/// a role tick's root and its `loom.runtime.run` child, both owned by a pid
/// that is gone, closes as `interrupted_by_roll` (matching manifest) or
/// `process_lost` (none) — and either way the run's trace then carries one
/// `loom.runtime.usage_missing` span naming `run_interrupted`, a child of the
/// run itself.
#[cfg(unix)]
#[test]
fn a_run_recovery_closes_leaves_a_usage_missing_span_on_its_trace() {
    for rolled in [true, false] {
        let (work, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let pid = dead_pid();
        let opened = Utc::now() - chrono::Duration::minutes(5);
        let journal = Journal::for_context(&work.path().join("execution.json"));
        let root = TraceContext::root(true);
        let mut scope = TraceAttributes::new();
        scope.insert("loom.sweep_id".into(), "role-judge-1".into());
        scope.insert("loom.role".into(), "judge".into());
        journal
            .start(root.clone(), None, SpanName::RoleAttempt, opened, scope.clone())
            .unwrap();
        let run = root.child_at(SpanName::RuntimeRun.as_str(), opened);
        scope.insert("loom.runtime".into(), "opencode".into());
        journal
            .start(run.clone(), Some(&root), SpanName::RuntimeRun, opened, scope)
            .unwrap();
        for context in [&root, &run] {
            journal.set_owner(context, pid).unwrap();
            journal.set_supervisor(context, pid).unwrap();
        }
        if rolled {
            write_manifest(
                state.path(),
                pause_manifest::MANIFEST_FILE,
                opened + chrono::Duration::minutes(1),
                vec![item("role-judge-1", pid, "resume", "paused", None)],
            );
        }
        recover(&journal, &mut Records::at(Some(state.path().to_path_buf())));

        let spans = closed(&journal);
        let run_span = spans
            .iter()
            .find(|span| span.name == SpanName::RuntimeRun)
            .unwrap();
        assert_eq!(
            run_span.attributes["loom.result"],
            if rolled { RESULT } else { "process_lost" }
        );
        let missing: Vec<_> = spans
            .iter()
            .filter(|span| span.name == SpanName::RuntimeUsageMissing)
            .collect();
        assert_eq!(missing.len(), 1, "rolled={rolled}: {spans:?}");
        assert_eq!(missing[0].attributes["loom.usage.missing_reason"], "run_interrupted");
        assert_eq!(missing[0].context.trace_id, root.trace_id);
        assert_eq!(missing[0].parent_span_id.as_ref(), Some(&run.span_id));
        assert_eq!(missing[0].attributes["loom.sweep_id"], "role-judge-1");
        assert_eq!(missing[0].attributes["loom.runtime"], "opencode");
    }
}

/// #15911: the marker names only runs nothing else speaks for. A run the
/// execution already measured keeps its `loom.runtime.usage` span and gets no
/// second word; a run closed before the daemon was lost, whose close pass
/// never followed, is marked like the one recovery closed itself.
#[cfg(unix)]
#[test]
fn recovery_marks_each_run_no_usage_span_covers() {
    let work = tempfile::tempdir().unwrap();
    let pid = dead_pid();
    let opened = Utc::now() - chrono::Duration::minutes(10);
    let journal = Journal::for_context(&work.path().join("execution.json"));
    let root = TraceContext::root(true);
    let scope = TraceAttributes::new();
    journal
        .start(root.clone(), None, SpanName::RoleAttempt, opened, scope.clone())
        .unwrap();
    let start_run = |at, with_usage: bool| {
        let run = root.child_at(SpanName::RuntimeRun.as_str(), at);
        let active = journal
            .start(run.clone(), Some(&root), SpanName::RuntimeRun, at, scope.clone())
            .unwrap();
        journal.set_owner(&run, pid).unwrap();
        journal.set_supervisor(&run, pid).unwrap();
        if with_usage {
            let ended = at + chrono::Duration::minutes(1);
            journal
                .finish(&active, ended, SpanStatus::Ok, scope.clone())
                .unwrap();
            let usage = SpanRecord {
                context: run.child_at(SpanName::RuntimeUsage.as_str(), at),
                parent_span_id: Some(run.span_id.clone()),
                name: SpanName::RuntimeUsage,
                started_at: at,
                ended_at: ended,
                status: SpanStatus::Ok,
                attributes: TraceAttributes::new(),
                events: Vec::new(),
                links: Vec::new(),
            };
            journal.append_completed(usage).unwrap();
        }
        run
    };
    let measured = start_run(opened, true);
    let unclosed = start_run(opened + chrono::Duration::minutes(2), false);
    journal.set_owner(&root, pid).unwrap();
    journal.set_supervisor(&root, pid).unwrap();

    recover(&journal, &mut Records::at(None));

    let spans = closed(&journal);
    let missing: Vec<_> = spans
        .iter()
        .filter(|span| span.name == SpanName::RuntimeUsageMissing)
        .collect();
    assert_eq!(missing.len(), 1, "{spans:?}");
    assert_eq!(missing[0].parent_span_id.as_ref(), Some(&unclosed.span_id));
    assert_ne!(missing[0].parent_span_id.as_ref(), Some(&measured.span_id));
}

/// H5 archives the manifest it finished; recovery that runs after still
/// finds the roll there.
#[cfg(unix)]
#[test]
fn an_archived_manifest_still_counts() {
    let (work, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let pid = dead_pid();
    let opened = Utc::now() - chrono::Duration::minutes(5);
    let journal = orphan(work.path(), pid, opened);
    write_manifest(
        state.path(),
        "roll-pause-manifest.rp-test.done.json",
        opened + chrono::Duration::minutes(1),
        vec![item("sweep-1", pid, "resume", "resumed", None)],
    );
    recover(&journal, &mut Records::at(Some(state.path().to_path_buf())));
    let spans = closed(&journal);
    assert_eq!(spans[0].attributes["loom.result"], RESULT);
    assert_eq!(spans[0].attributes[DISPOSITION], "paused");
}

/// A journal with a live owner is left alone, and the manifests are not even
/// read for it.
#[test]
fn a_live_journal_is_not_recovered_and_reads_no_manifest() {
    let work = tempfile::tempdir().unwrap();
    let journal = orphan(work.path(), std::process::id(), Utc::now());
    let mut records = Records::at(Some(work.path().to_path_buf()));
    recover(&journal, &mut records);
    assert_eq!(journal.active().unwrap().len(), 1);
    assert!(records.loaded.is_none());
}

/// The old binary's path: H4 notes the pid it stops, and the role tick that
/// owned that child reads the note once.
#[test]
fn a_noted_stop_is_read_once_by_the_span_its_child_owns() {
    let work = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&work.path().join("execution.json"));
    let context = TraceContext::root(true);
    let active = journal
        .start(context.clone(), None, SpanName::RoleAttempt, Utc::now(), TraceAttributes::new())
        .unwrap();
    let span = Span { journal, active };
    let pid = 2_000_000_001; // never a real pid: no other test can note it
    span.journal.set_owner(&context, pid).unwrap();
    assert_eq!(stopped(&span), None, "nothing noted");
    note_stopped(Some(pid), "role-champion-1", RollDisposition::BudgetMissed);
    let roll = stopped(&span).expect("the noted stop");
    assert_eq!(roll.disposition, RollDisposition::BudgetMissed);
    assert_eq!(stopped(&span), None, "consumed");

    let mut close = attributes(&[
        ("loom.result", "failure"),
        (role_failure::FAILURE_CLASS, "exit-143"),
        ("loom.admission.reason", "x"),
    ]);
    roll.apply(&mut close);
    assert_eq!(close["loom.result"], RESULT);
    assert_eq!(close[DISPOSITION], "budget-missed");
    assert_eq!(close[ITEM_ID], "role-champion-1");
    assert!(!close.contains_key(role_failure::FAILURE_CLASS));
    assert_eq!(close["loom.admission.reason"], "x", "unrelated attributes stay");
}

#[test]
fn the_resumed_from_note_is_taken_once() {
    assert_eq!(take_resumed_from(), None);
    set_resumed_from("role-judge-7");
    assert_eq!(take_resumed_from().as_deref(), Some("role-judge-7"));
    assert_eq!(take_resumed_from(), None);
}

const COLLECTOR_CONFIG: &str =
    include_str!("../../../../../defaults/observability/collector/config.yaml");

#[test]
fn gateway_collector_keeps_every_roll_attribute() {
    let mut current = String::new();
    let mut keep = std::collections::BTreeSet::new();
    for line in COLLECTOR_CONFIG.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- context:") {
            current = rest.trim().to_string();
        }
        if current == "span" && trimmed.contains("keep_keys(") {
            keep.extend(trimmed.split('"').skip(1).step_by(2).map(str::to_string));
        }
    }
    for key in KEYS {
        assert!(keep.contains(key), "collector span keep_keys lacks {key}");
    }
}

/// End to end through `role_invocation` (tracing needs the `otlp` feature):
/// a tick whose child H4 stopped closes `interrupted_by_roll`, unset, with no
/// failure; a resumed tick names the run it continues.
#[cfg(feature = "otlp")]
mod role_tick {
    use super::super::super::{
        role_child_exited, role_child_spawned, role_command, role_invocation, RoleTrace,
    };
    use super::*;
    use crate::role_runner::RoleTickOutcome;
    use crate::telemetry::trace::store::TraceStore;

    fn traced_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
        std::fs::write(
            dir.path().join(".loom/config.json"),
            r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
        )
        .unwrap();
        dir
    }

    fn root_span(root: &Path, trace: &RoleTrace) -> crate::telemetry::trace::SpanRecord {
        let store = TraceStore::new(root);
        let journal = Journal::for_context(&store.path(root, &trace.execution));
        let mut spans = Vec::new();
        journal
            .drain(|s| {
                spans.push(s);
                Ok(())
            })
            .unwrap();
        spans
            .into_iter()
            .find(|s| s.context == trace.context)
            .unwrap()
    }

    /// Launch a real child; `stop` notes it stopped by the roll first.
    fn launch(stop: bool) {
        let mut command = Command::new("true");
        role_command(&mut command);
        let mut child = command.spawn().unwrap();
        role_child_spawned(child.id());
        if stop {
            note_stopped(Some(child.id()), "role-judge-9", RollDisposition::Requeued);
        }
        child.wait().unwrap();
        role_child_exited("signal");
    }

    #[test]
    #[serial_test::serial] // `loom.repo` resolution reads the process-global `LOOM_REPO`
    fn a_tick_the_roll_stopped_closes_interrupted_and_reports_no_failure() {
        let dir = traced_root();
        let (_, trace) = role_invocation(dir.path(), "judge", || {
            launch(true);
            RoleTickOutcome::Failure("exited with signal 15".into())
        });
        let trace = trace.unwrap();
        assert!(trace.failure.is_none(), "an interrupted tick is not a failed one");
        let root = root_span(dir.path(), &trace);
        assert_eq!(root.attributes["loom.result"], RESULT);
        assert_eq!(root.attributes[DISPOSITION], "requeued");
        assert_eq!(root.attributes[ITEM_ID], "role-judge-9");
        assert!(!root.attributes.contains_key(role_failure::FAILURE_CLASS));
        assert_eq!(root.status, SpanStatus::Unset);
    }

    #[test]
    #[serial_test::serial]
    fn a_roll_stopped_tick_exports_roll_interrupted_not_pre_launch() {
        use super::super::super::role_invocation_classified;
        use crate::observability::lifecycle::{note_role_failure, RoleFailure};
        let dir = traced_root();
        for noted in [false, true] {
            let (_, trace, class) = role_invocation_classified(dir.path(), "judge", || {
                launch(true);
                if noted {
                    note_role_failure(RoleFailure::new("exit-1", Some(1), "exited"));
                }
                RoleTickOutcome::Failure("exited with signal 15".into())
            });
            assert!(trace.unwrap().failure.is_none());
            assert_eq!(class.as_ref().map(RoleFailure::class), Some("roll-interrupted"));
        }
        let (_, _, class) = role_invocation_classified(dir.path(), "judge", || {
            launch(false);
            RoleTickOutcome::Failure("exit 1".into())
        });
        assert!(class.is_none(), "an unstopped failure keeps its class on the span");
    }

    #[test]
    #[serial_test::serial]
    fn an_unstopped_failure_still_closes_as_failure() {
        let dir = traced_root();
        let (_, trace) = role_invocation(dir.path(), "judge", || {
            launch(false);
            RoleTickOutcome::Failure("exit 1".into())
        });
        let trace = trace.unwrap();
        let root = root_span(dir.path(), &trace);
        assert_eq!(root.attributes["loom.result"], "failure");
        assert_eq!(root.status, SpanStatus::Error);
        assert!(!root.attributes.contains_key(DISPOSITION));
    }

    /// AC: the resumed run's span carries the link to the interrupted span.
    #[test]
    #[serial_test::serial]
    fn a_resumed_tick_names_the_run_it_continues() {
        let dir = traced_root();
        set_resumed_from("role-judge-9");
        let (_, trace) = role_invocation(dir.path(), "judge", || {
            launch(false);
            RoleTickOutcome::Success
        });
        let root = root_span(dir.path(), &trace.unwrap());
        assert_eq!(root.attributes["loom.result"], "success");
        assert_eq!(root.attributes[RESUMED_FROM], "role-judge-9");
        assert_eq!(take_resumed_from(), None, "the note does not leak to the next tick");
    }
}

/// #15911: `finish_abandoned` re-checks ownership under the journal lock. A
/// root a supervisor adopted between recovery's unlocked check and that
/// locked one stays open, and the call says so, so `recover` writes no
/// `usage_missing` marker for a run that is still live.
#[cfg(unix)]
#[test]
fn finish_abandoned_reports_a_root_it_left_open() {
    let work = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&work.path().join("execution.json"));
    let root = TraceContext::root(true);
    journal
        .start(
            root.clone(),
            None,
            SpanName::RoleAttempt,
            Utc::now() - chrono::Duration::minutes(5),
            TraceAttributes::new(),
        )
        .unwrap();
    // The locked re-check sees the adopted root as not abandoned.
    let closed_now = journal
        .finish_abandoned(|_| false, TraceAttributes::new())
        .unwrap();
    assert!(!closed_now, "an adopted root must not report as closed");
    assert_eq!(journal.active().unwrap().len(), 1, "the root stays open");
    let closed_now = journal
        .finish_abandoned(|_| true, TraceAttributes::new())
        .unwrap();
    assert!(closed_now);
    assert!(journal.active().unwrap().is_empty());
}

/// #15911: durable "usage owed" state. Each test stops a daemon at one of the
/// two boundaries where every span is closed and no usage record is yet
/// written, then recovers in a fresh pass (and a second one, as a second
/// daemon would), and checks the journal retires only once the run carries
/// exactly one usage record of either kind.
#[cfg(unix)]
mod usage_owed {
    use super::super::super::{
        role_child_exited, role_child_spawned, role_command, role_invocation_classified,
        usage_owed, RoleTrace,
    };
    use super::*;
    use crate::observability::runtime_usage::missing::UsageMissing;
    use crate::role_runner::RoleTickOutcome;
    use crate::telemetry::trace::journal::recovery_stop::{self, Stop};
    use crate::telemetry::trace::store::TraceStore;

    fn traced_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
        std::fs::write(
            dir.path().join(".loom/config.json"),
            r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
        )
        .unwrap();
        dir
    }

    /// Launch a real child as the role runner does, and journal the
    /// `loom.runtime.run` span its wrapper would, closed when it exits.
    fn launch(root: &Path) {
        let mut command = Command::new("true");
        let execution = role_command(&mut command).unwrap();
        let path = TraceStore::new(root).path(root, &execution);
        let saved = TraceStore::load(&path).unwrap();
        let journal = Journal::for_context(&path);
        let at = Utc::now();
        let mut scope = TraceAttributes::new();
        scope.insert("loom.runtime".into(), "opencode".into());
        let run = journal
            .start(
                saved.context.child_at(SpanName::RuntimeRun.as_str(), at),
                Some(&saved.context),
                SpanName::RuntimeRun,
                at,
                scope,
            )
            .unwrap();
        let mut child = command.spawn().unwrap();
        role_child_spawned(child.id());
        child.wait().unwrap();
        journal
            .finish(&run, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
            .unwrap();
        role_child_exited("success");
    }

    fn journal_of(root: &Path, trace: &RoleTrace) -> Journal {
        Journal::for_context(&TraceStore::new(root).path(root, &trace.execution))
    }

    /// What a backfill pass does after recovery: drain, then try to retire.
    fn drain_and_retire(journal: &Journal) -> bool {
        journal.drain(|_| Ok(())).unwrap();
        journal.retire_if_drained().unwrap()
    }

    fn usage_missing(journal: &Journal) -> Vec<SpanRecord> {
        journal
            .completed()
            .unwrap()
            .into_iter()
            .filter(|span| span.name == SpanName::RuntimeUsageMissing)
            .collect()
    }

    /// The owner of every unpaid debt in `journal` exits: what a daemon stop
    /// leaves, seen from the daemon that starts next.
    fn owners_gone(journal: &Journal) {
        let gone = dead_pid();
        for owed in journal.owed().unwrap() {
            journal.set_owner(&owed.record.context, gone).unwrap();
            journal.set_supervisor(&owed.record.context, gone).unwrap();
        }
    }

    /// Two recoveries, through two handles on one file, as two daemons run it.
    fn recover_twice(journal: &Journal) {
        recover(journal, &mut Records::at(None));
        recover(&Journal::from_path(journal.path().to_path_buf()), &mut Records::at(None));
    }

    /// A noted invocation, finished as the runner finishes one: the run and
    /// the root closed, and the usage it is owed already in the journal.
    fn invoked(root: &Path) -> RoleTrace {
        usage_owed::note();
        let (outcome, trace, _) = role_invocation_classified(root, "ratification-ee", || {
            launch(root);
            RoleTickOutcome::Success
        });
        assert!(matches!(outcome, RoleTickOutcome::Success));
        assert!(!usage_owed::take(), "the invocation took the note");
        trace.unwrap()
    }

    /// Boundary 1: the daemon stops after the run and the root closed
    /// (`finish_execution`) and before `close_session`. The debt written
    /// before the root closed keeps the journal; a live daemon's debt is left
    /// alone; once that daemon is gone, recovery pays it with one
    /// `run_interrupted` span on the root, and only then does it retire.
    #[test]
    #[serial_test::serial]
    fn a_stop_between_finish_execution_and_close_session_still_gets_its_usage_word() {
        let dir = traced_root();
        let trace = invoked(dir.path());
        let journal = journal_of(dir.path(), &trace);
        assert!(journal.active().unwrap().is_empty(), "the run and the root are closed");
        let owed = journal.owed().unwrap();
        assert_eq!(owed.len(), 1, "the debt was journalled before the root closed");
        assert_eq!(owed[0].owner_pid, std::process::id());
        assert_eq!(owed[0].record.parent_span_id.as_ref(), Some(&trace.context.span_id));
        let root_closed = journal
            .completed()
            .unwrap()
            .iter()
            .position(|span| span.context == trace.context);
        assert!(root_closed.is_some(), "the root closed after the debt was owed");

        assert!(!drain_and_retire(&journal), "a journal that owes usage does not retire");
        recover_twice(&journal);
        assert_eq!(journal.owed().unwrap().len(), 1, "a live daemon's debt is untouched");
        assert!(usage_missing(&journal).is_empty());
        assert!(!drain_and_retire(&journal));

        owners_gone(&journal);
        recover_twice(&journal);
        let missing = usage_missing(&journal);
        assert_eq!(missing.len(), 1, "one word, not one per recovery or per span: {missing:?}");
        assert_eq!(missing[0].attributes["loom.usage.missing_reason"], "run_interrupted");
        assert_eq!(missing[0].parent_span_id.as_ref(), Some(&trace.context.span_id));
        assert_eq!(missing[0].context.trace_id, trace.context.trace_id);
        assert_eq!(missing[0].attributes["loom.lane"], "ratification");
        assert_eq!(missing[0].attributes["loom.sweep_id"], trace.execution);
        assert!(journal.owed().unwrap().is_empty());
        assert!(drain_and_retire(&journal), "paid, drained, retired");
    }

    /// The ordinary path: the close pass's own record pays the debt — the
    /// same append, no separate clearing write — the journal retires, and a
    /// later recovery adds nothing.
    #[test]
    #[serial_test::serial]
    fn the_close_pass_record_pays_the_debt_by_itself() {
        let dir = traced_root();
        let trace = invoked(dir.path());
        let journal = journal_of(dir.path(), &trace);
        crate::role_tick_telemetry::usage::journal_missing(
            dir.path(),
            &trace,
            "ratification-ee",
            Utc::now(),
            Some("opencode"),
            UsageMissing::NoModelSession,
        );
        assert!(journal.owed().unwrap().is_empty(), "the close pass's span paid it");
        owners_gone(&journal);
        recover_twice(&journal);
        let missing = usage_missing(&journal);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert_eq!(missing[0].attributes["loom.usage.missing_reason"], "no_model_session");
        assert!(drain_and_retire(&journal));
    }

    /// A journal holding a root and its run whose owner and supervisor are
    /// gone: what a lost daemon leaves for recovery.
    fn orphaned_run(dir: &Path) -> (Journal, TraceContext, TraceContext) {
        let pid = dead_pid();
        let opened = Utc::now() - chrono::Duration::minutes(5);
        let journal = Journal::for_context(&dir.join("execution.json"));
        let root = TraceContext::root(true);
        let mut scope = TraceAttributes::new();
        scope.insert("loom.sweep_id".into(), "role-judge-1".into());
        journal
            .start(root.clone(), None, SpanName::RoleAttempt, opened, scope.clone())
            .unwrap();
        let run = root.child_at(SpanName::RuntimeRun.as_str(), opened);
        journal
            .start(run.clone(), Some(&root), SpanName::RuntimeRun, opened, scope)
            .unwrap();
        for context in [&root, &run] {
            journal.set_owner(context, pid).unwrap();
            journal.set_supervisor(context, pid).unwrap();
        }
        (journal, root, run)
    }

    /// Boundary 2: recovery itself stops — after owing its markers and before
    /// closing anything, or after closing the spans and before paying the
    /// markers (where `finish_abandoned` then `journal_unread_runs` used to
    /// leave nothing open and nothing written). Either way the journal keeps,
    /// and the next recovery finishes with one marker on the run.
    #[test]
    fn a_stop_inside_recovery_leaves_the_markers_owed_not_lost() {
        for stop in [Stop::AfterMarkersOwed, Stop::AfterSpansClosed] {
            let work = tempfile::tempdir().unwrap();
            let (journal, root, run) = orphaned_run(work.path());
            recovery_stop::arm(stop);
            recover(&journal, &mut Records::at(None));

            let open = journal.active().unwrap().len();
            assert_eq!(open, if stop == Stop::AfterMarkersOwed { 2 } else { 0 }, "{stop:?}");
            assert_eq!(journal.owed().unwrap().len(), 1, "{stop:?}: the run's marker is owed");
            assert!(usage_missing(&journal).is_empty(), "{stop:?}");
            assert!(!drain_and_retire(&journal), "{stop:?}: an owing journal does not retire");

            owners_gone(&journal);
            recover_twice(&journal);
            let missing = usage_missing(&journal);
            assert_eq!(missing.len(), 1, "{stop:?}: {missing:?}");
            assert_eq!(missing[0].parent_span_id.as_ref(), Some(&run.span_id), "{stop:?}");
            assert_eq!(missing[0].attributes["loom.usage.missing_reason"], "run_interrupted");
            assert!(journal.active().unwrap().is_empty(), "{stop:?}");
            assert!(journal.owed().unwrap().is_empty(), "{stop:?}");
            let closed = journal.completed().unwrap();
            assert!(closed.iter().any(|span| span.context == root), "{stop:?}: root closed");
            assert!(drain_and_retire(&journal), "{stop:?}");
        }
    }

    /// The stale quarantine moves files where recovery never looks, so it
    /// keeps a journal that still owes, however old and drained, and takes it
    /// once the debt is paid.
    #[test]
    #[serial_test::serial]
    fn the_stale_quarantine_keeps_a_journal_that_still_owes() {
        let dir = traced_root();
        let trace = invoked(dir.path());
        let journal = journal_of(dir.path(), &trace);
        journal.drain(|_| Ok(())).unwrap();
        let age = |path: &Path| {
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        let (hour, day) =
            (std::time::Duration::from_secs(3600), std::time::Duration::from_secs(24 * 3600));
        age(journal.path());
        assert!(!journal.retire_stale(hour, day).unwrap(), "an owing journal stays put");
        owners_gone(&journal);
        recover(&journal, &mut Records::at(None));
        journal.drain(|_| Ok(())).unwrap();
        age(journal.path());
        assert!(journal.retire_stale(hour, day).unwrap(), "paid, it is quarantined as before");
    }

    /// Fleet hosts upgrade in place: a journal the previous daemon wrote has
    /// no debt entry, owes nothing, and recovers and retires as it did.
    #[test]
    fn a_journal_from_before_the_debt_existed_retires_as_before() {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("execution.jsonl");
        let root = TraceContext::root(true);
        let record = SpanRecord {
            context: root,
            parent_span_id: None,
            name: SpanName::RoleAttempt,
            started_at: Utc::now(),
            ended_at: Utc::now(),
            status: SpanStatus::Ok,
            attributes: TraceAttributes::new(),
            events: Vec::new(),
            links: Vec::new(),
        };
        let line = serde_json::json!({"event": "Completed", "span": record});
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let journal = Journal::from_path(path);
        assert!(journal.owed().unwrap().is_empty());
        recover(&journal, &mut Records::at(None));
        assert!(usage_missing(&journal).is_empty());
        assert!(drain_and_retire(&journal));
    }

    /// The recover-level regression the review asked for: recovery blocks
    /// reading the pause manifest (a FIFO) between its unlocked ownership
    /// check and the locked one; meanwhile a supervisor adopts the root. The
    /// root stays open and no marker is owed or written for its live run.
    /// Fails when recovery acts on its unlocked snapshot.
    #[test]
    fn recovery_neither_closes_nor_marks_a_root_adopted_mid_pass() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let (work, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (journal, root, run) = orphaned_run(work.path());
        let active = journal.active().unwrap();
        let run_span = active.iter().find(|s| s.record.context == run).unwrap();
        journal
            .finish(run_span, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
            .unwrap();
        let fifo = state.path().join(pause_manifest::MANIFEST_FILE);
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

        let recovering = {
            let journal = journal.clone();
            let state = state.path().to_path_buf();
            std::thread::spawn(move || recover(&journal, &mut Records::at(Some(state))))
        };
        // A non-blocking open for writing succeeds once recovery has the FIFO
        // open for reading: it is past its unlocked check, waiting on the read.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let writer = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
            {
                Ok(writer) => break writer,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => panic!("recovery never read the manifest: {error}"),
            }
        };
        journal.set_supervisor(&root, std::process::id()).unwrap();
        drop(writer);
        recovering.join().unwrap();

        let open = journal.active().unwrap();
        assert_eq!(open.len(), 1, "the adopted root stays open");
        assert_eq!(open[0].record.context, root);
        assert!(journal.owed().unwrap().is_empty(), "nothing is owed for a live run");
        assert!(usage_missing(&journal).is_empty(), "nor written");
    }
}
