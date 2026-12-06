use super::*;
use std::cell::Cell;
use std::sync::Arc;

fn parent_dir_syncs() -> usize {
    PARENT_DIR_SYNCS.with(Cell::get)
}

fn cursor_commits() -> usize {
    CURSOR_COMMITS.with(Cell::get)
}

fn reset_barrier_counts() {
    PARENT_DIR_SYNCS.with(|slot| slot.set(0));
    CURSOR_COMMITS.with(|slot| slot.set(0));
}

fn start(journal: &Journal, parent: &TraceContext) -> ActiveSpan {
    journal
        .start(
            parent.child(),
            Some(parent),
            SpanName::RoleAttempt,
            Utc::now(),
            [
                ("loom.role".into(), "judge".into()),
                ("api_key".into(), "PRIVATE_SENTINEL".into()),
            ]
            .into(),
        )
        .unwrap()
}

#[test]
fn restart_preserves_ids_attempts_privacy_and_failed_delivery_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("execution.json");
    let journal = Journal::for_context(&path);
    let root = TraceContext::root(true);
    let first = start(&journal, &root);
    journal
        .finish(
            &first,
            Utc::now(),
            SpanStatus::Error,
            [("loom.judge_verdict".into(), "rejected".into())].into(),
        )
        .unwrap();
    let reopened = Journal::for_context(&path);
    let second = start(&reopened, &root);
    assert_eq!(second.record.attributes["loom.attempt"], "2");
    assert_eq!(reopened.active().unwrap().len(), 1);
    reopened
        .finish(&second, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    assert!(reopened
        .drain(|_| anyhow::bail!("queue unavailable"))
        .is_err());
    let mut spans = Vec::new();
    assert_eq!(
        reopened
            .drain(|span| {
                spans.push(span);
                Ok(())
            })
            .unwrap(),
        2
    );
    assert_eq!(spans[0].context, first.record.context);
    assert_eq!(spans[1].context, second.record.context);
    assert_eq!(spans[0].status, SpanStatus::Error);
    assert_eq!(spans[1].status, SpanStatus::Ok);
    assert_eq!(
        reopened
            .drain(|_| panic!("cursor must skip delivered records"))
            .unwrap(),
        0
    );
    assert!(!std::fs::read_to_string(reopened.path())
        .unwrap()
        .contains("PRIVATE_SENTINEL"));
}

#[test]
fn concurrent_process_style_writers_use_production_retry_without_lost_completions() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(Journal::for_context(&dir.path().join("execution.json")));
    let root = TraceContext::root(true);
    let started = Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let journal = journal.clone();
            let parent = root.clone();
            let started = started.clone();
            std::thread::spawn(move || {
                started.wait();
                let active = journal
                    .start(
                        parent.child(),
                        Some(&parent),
                        SpanName::Tool,
                        Utc::now(),
                        Default::default(),
                    )
                    .unwrap();
                journal
                    .finish(&active, Utc::now(), SpanStatus::Ok, Default::default())
                    .unwrap();
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert!(journal.active().unwrap().is_empty());
    let mut ids = std::collections::BTreeSet::new();
    assert_eq!(
        journal
            .drain(|s| {
                assert!(ids.insert(s.context.span_id.as_str().to_owned()));
                Ok(())
            })
            .unwrap(),
        4
    );
}

#[test]
fn slow_queue_acceptance_does_not_hold_the_worker_append_lock() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let root = TraceContext::root(true);
    let initial = start(&journal, &root);
    journal
        .finish(&initial, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    let mut next = None;
    assert_eq!(
        journal
            .drain(|_| {
                let active = start(&journal, &root);
                journal.finish(&active, Utc::now(), SpanStatus::Ok, Default::default())?;
                next = Some(active.record.context);
                Ok(())
            })
            .unwrap(),
        1
    );
    assert_eq!(
        journal
            .drain(|s| {
                assert_eq!(Some(s.context), next);
                Ok(())
            })
            .unwrap(),
        1
    );
}

#[test]
fn owner_transfer_persists_its_own_time_independent_of_semantic_start() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let semantic_start = Utc::now() - chrono::Duration::hours(6);
    let span = journal
        .start(
            TraceContext::root(true),
            None,
            SpanName::Sweep,
            semantic_start,
            Default::default(),
        )
        .unwrap();
    let before_transfer = Utc::now();
    journal.set_owner(&span.record.context, 42).unwrap();
    let restored = Journal::for_context(&dir.path().join("execution.json"))
        .active()
        .unwrap();
    assert_eq!(restored[0].record.started_at, semantic_start);
    assert_eq!(restored[0].owner_pid, 42);
    assert!(restored[0].owner_observed_at.unwrap() >= before_transfer);
    // Old journals have no owner observation clock; decoding must not invent one.
    let mut legacy = serde_json::to_value(&span).unwrap();
    legacy.as_object_mut().unwrap().remove("owner_observed_at");
    assert!(serde_json::from_value::<ActiveSpan>(legacy)
        .unwrap()
        .owner_observed_at
        .is_none());
}

/// #15418: a seat drawn after the run span opened reaches it through a
/// re-appended `Started` entry — the open span gains the attribute and its
/// completion carries it, export is untouched, and a completed span is final.
#[test]
fn an_annotation_reaches_the_open_span_and_its_completion_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = || dir.path().join("execution.json");
    let journal = Journal::for_context(&path());
    let root = TraceContext::root(true);
    let sweep = journal
        .start(root.clone(), None, SpanName::Sweep, Utc::now(), Default::default())
        .unwrap();
    let run = journal
        .start(
            root.child(),
            Some(&root),
            SpanName::RuntimeRun,
            Utc::now(),
            [("loom.runtime".into(), "claude".into())].into(),
        )
        .unwrap();
    journal.set_owner(&run.record.context, 42).unwrap();
    // The sweep completes before anything is annotated: a completion is final.
    journal
        .finish(&sweep, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    let seat = [("llm.account".into(), "agent-2".into())].into();

    // A span this journal does not hold open, under another name, or closed.
    assert!(!journal
        .annotate_active(&root.derived_child(&["nowhere"]), SpanName::RuntimeRun, &seat)
        .unwrap());
    assert!(!journal
        .annotate_active(&run.record.context, SpanName::Sweep, &seat)
        .unwrap());
    let closed = journal.completed().unwrap();
    assert_eq!(closed.len(), 1, "only the sweep has completed");
    assert!(!journal
        .annotate_active(&sweep.record.context, SpanName::Sweep, &seat)
        .unwrap());
    assert!(!journal.completed().unwrap()[0]
        .attributes
        .contains_key("llm.account"));
    assert!(journal
        .annotate_active(&run.record.context, SpanName::RuntimeRun, &seat)
        .unwrap());
    assert!(journal
        .annotate_active(
            &run.record.context,
            SpanName::RuntimeRun,
            &[("llm.account".into(), "agent-3".into())].into()
        )
        .unwrap());

    // Restore from disk, the way the daemon's closer reads it.
    let journal = Journal::for_context(&path());
    let active = journal.active().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].record.context, run.record.context);
    assert_eq!(active[0].record.started_at, run.record.started_at);
    assert_eq!(active[0].record.attributes["loom.runtime"], "claude");
    assert_eq!(active[0].record.attributes["llm.account"], "agent-3", "the latest draw wins");
    assert_eq!(
        active[0].owner_pid, 42,
        "an owner transfer recorded before the annotation survives it"
    );

    // Export delivers completions only: the re-appended entries are invisible.
    let mut exported = Vec::new();
    assert_eq!(
        journal
            .drain(|record| {
                exported.push(record);
                Ok(())
            })
            .unwrap(),
        1
    );
    assert_eq!(exported[0].name, SpanName::Sweep);
    assert!(!exported[0].attributes.contains_key("llm.account"));

    journal
        .finish(
            &active[0],
            Utc::now(),
            SpanStatus::Ok,
            [("loom.result".into(), "success".into())].into(),
        )
        .unwrap();
    let completed = journal.completed().unwrap();
    assert_eq!(completed.len(), 2);
    assert_eq!(completed[1].attributes["llm.account"], "agent-3");
    assert_eq!(completed[1].attributes["loom.result"], "success");
    assert!(!journal
        .annotate_active(&run.record.context, SpanName::RuntimeRun, &seat)
        .unwrap());
    assert_eq!(journal.completed().unwrap()[1].attributes["llm.account"], "agent-3");

    // The extra entries do not keep a fully exported journal from retiring.
    assert_eq!(journal.drain(|_| Ok(())).unwrap(), 1);
    assert!(journal.retire_if_drained().unwrap());
}

#[test]
fn held_lock_has_a_bounded_production_retry_budget() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let _held = journal.lock().unwrap();
    let started = std::time::Instant::now();
    assert!(journal
        .start(TraceContext::root(true), None, SpanName::Sweep, Utc::now(), Default::default())
        .is_err());
    assert!(started.elapsed() >= std::time::Duration::from_millis(1000));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "must not wait indefinitely"
    );
}

#[test]
fn incomplete_tail_waits_for_locked_restart_recovery_and_new_completion() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let root = TraceContext::root(true);
    let active = start(&journal, &root);
    journal
        .finish(&active, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    let complete_bytes = std::fs::read(journal.path()).unwrap();
    OpenOptions::new()
        .append(true)
        .open(journal.path())
        .unwrap()
        .write_all(b"{\"event\":")
        .unwrap();
    assert_eq!(journal.drain(|_| Ok(())).unwrap(), 1);
    assert!(
        std::fs::metadata(journal.path()).unwrap().len() > complete_bytes.len() as u64,
        "drain does not acknowledge a partial record"
    );
    let reopened = Journal::for_context(&dir.path().join("execution.json"));
    let next = start(&reopened, &root);
    reopened
        .finish(&next, Utc::now(), SpanStatus::Error, Default::default())
        .unwrap();
    let recovered = std::fs::read(journal.path()).unwrap();
    assert!(recovered.starts_with(&complete_bytes));
    let mut delivered = Vec::new();
    assert_eq!(
        reopened
            .drain(|s| {
                delivered.push(s);
                Ok(())
            })
            .unwrap(),
        1
    );
    assert_eq!(delivered[0].context, next.record.context);
    assert_eq!(delivered[0].status, SpanStatus::Error);
    assert!(reopened.active().unwrap().is_empty());
}

#[test]
fn crash_between_queue_and_cursor_replays_stable_ids() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let active = start(&journal, &TraceContext::root(true));
    journal
        .finish(&active, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    let mut first = None;
    journal
        .drain(|s| {
            first = Some(s.context);
            Ok(())
        })
        .unwrap();
    std::fs::remove_file(journal.path().with_extension("cursor")).unwrap();
    journal
        .drain(|s| {
            assert_eq!(Some(s.context), first);
            Ok(())
        })
        .unwrap();
}

#[test]
fn parent_directory_is_synced_to_link_a_new_journal_not_on_every_lock() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let sweep = |journal: &Journal| {
        journal
            .start(TraceContext::root(true), None, SpanName::Sweep, Utc::now(), Default::default())
            .unwrap()
    };
    reset_barrier_counts();
    // The lock that creates the journal must durably link it: the directory
    // entry is what a later reader reaches the fsynced records through.
    let root = sweep(&journal);
    assert_eq!(parent_dir_syncs(), 1, "a newly created journal must be linked durably");
    // Every lock after the first record exists finds the directory entry
    // already durable, so the barrier buys nothing (Issue #8643).
    let child = start(&journal, &root.record.context);
    journal.set_owner(&root.record.context, 42).unwrap();
    journal
        .finish(&child, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    journal
        .finish(&root, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    journal.active().unwrap();
    assert_eq!(parent_dir_syncs(), 1, "later locks must not re-link an existing journal");
    // A journal deleted by retirement is a new file again, and is re-linked.
    assert_eq!(journal.drain(|_| Ok(())).unwrap(), 2);
    assert!(journal.retire_if_drained().unwrap());
    reset_barrier_counts();
    sweep(&journal);
    assert_eq!(parent_dir_syncs(), 1, "a re-created journal must be linked durably again");
}

#[test]
fn drain_commits_the_cursor_per_delivered_record_not_per_entry() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let root = TraceContext::root(true);
    for _ in 0..3 {
        let active = start(&journal, &root);
        journal
            .finish(&active, Utc::now(), SpanStatus::Ok, Default::default())
            .unwrap();
    }
    // A trailing entry that delivers nothing: it still has to be scanned past
    // so the cursor can reach EOF, but it needs no barrier of its own.
    let trailing = start(&journal, &root);
    journal.set_owner(&trailing.record.context, 42).unwrap();
    journal
        .finish(&trailing, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    journal.set_owner(&trailing.record.context, 43).unwrap();
    reset_barrier_counts();
    assert_eq!(journal.drain(|_| Ok(())).unwrap(), 4);
    // 10 journal entries, 4 of them delivered: one commit per delivery plus a
    // single one for the undelivered tail, not one per entry (Issue #8643).
    assert_eq!(cursor_commits(), 5);
    assert_eq!(
        std::fs::read_to_string(journal.path().with_extension("cursor"))
            .unwrap()
            .parse::<u64>()
            .unwrap(),
        std::fs::metadata(journal.path()).unwrap().len(),
        "the cursor still reaches EOF so the journal can retire"
    );
}

#[test]
fn a_failed_delivery_replays_only_the_record_it_failed_on() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let root = TraceContext::root(true);
    let mut contexts = Vec::new();
    for _ in 0..3 {
        let active = start(&journal, &root);
        journal
            .finish(&active, Utc::now(), SpanStatus::Ok, Default::default())
            .unwrap();
        contexts.push(active.record.context);
    }
    let mut delivered = Vec::new();
    assert!(journal
        .drain(|span| {
            delivered.push(span.context);
            anyhow::ensure!(delivered.len() < 3, "queue unavailable");
            Ok(())
        })
        .is_err());
    assert_eq!(delivered, contexts);
    // Batching the cursor across *undelivered* entries must not widen the
    // replay window: every record the queue durably accepted stays accepted.
    let mut replayed = Vec::new();
    assert_eq!(
        journal
            .drain(|span| {
                replayed.push(span.context);
                Ok(())
            })
            .unwrap(),
        1
    );
    assert_eq!(replayed, contexts[2..]);
}

fn hold_drain_lock(journal: &Journal) -> File {
    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(journal.path().with_extension("drain-lock"))
        .unwrap();
    held.try_lock().unwrap();
    held
}

#[test]
fn a_briefly_held_drain_lock_is_waited_out() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let held = hold_drain_lock(&journal);
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        drop(held);
    });
    assert_eq!(journal.drain(|_| Ok(())).unwrap(), 0);
    release.join().unwrap();
}

#[test]
fn a_drain_lock_held_past_the_bound_still_reports_drain_busy() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let _held = hold_drain_lock(&journal);
    let error = journal.drain(|_| Ok(())).unwrap_err();
    assert!(format!("{error:#}").contains("trace journal drain busy"));
}

#[test]
fn representative_journal_overhead_is_measured() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let root = TraceContext::root(true);
    let began = std::time::Instant::now();
    for _ in 0..100 {
        let active = start(&journal, &root);
        journal
            .finish(&active, Utc::now(), SpanStatus::Ok, Default::default())
            .unwrap();
    }
    eprintln!(
        "100 persisted trace starts/completions: {:?}, {} bytes",
        began.elapsed(),
        std::fs::metadata(journal.path()).unwrap().len()
    );
    assert_eq!(journal.drain(|_| Ok(())).unwrap(), 100);
}

#[test]
fn terminal_context_is_retired_only_after_durable_acceptance_and_all_children_finish() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("root.json");
    std::fs::write(&path, "context").unwrap();
    let journal = Journal::for_context(&path);
    let root = journal
        .start(TraceContext::root(true), None, SpanName::Sweep, Utc::now(), Default::default())
        .unwrap();
    let child = start(&journal, &root.record.context);
    journal.set_owner(&root.record.context, 42).unwrap();
    assert!(journal
        .active()
        .unwrap()
        .iter()
        .any(|s| s.record.context == root.record.context && s.owner_pid == 42));
    journal
        .finish(&root, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    journal.drain(|_| Ok(())).unwrap();
    assert!(!journal.retire_if_drained().unwrap());
    assert!(path.exists());
    journal
        .finish(&child, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    assert!(!journal.retire_if_drained().unwrap());
    journal.drain(|_| Ok(())).unwrap();
    assert!(journal.retire_if_drained().unwrap());
    assert!(!path.exists());
    assert!(!journal.path().exists());
}

/// #15911: `retire_if_drained` unlinks a drained journal while holding its
/// lock. A writer that opened the path inside that window — a run's close
/// pass appending its usage span just as the backfill retired the journal —
/// must not lock the unlinked inode and append into it, where no drain would
/// ever read the span back.
#[test]
fn a_writer_that_waited_out_a_retire_lands_in_a_journal_a_drain_can_read() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar = dir.path().join("execution.json");
    let journal = Journal::for_context(&sidecar);
    let root = journal
        .start(TraceContext::root(true), None, SpanName::Sweep, Utc::now(), Default::default())
        .unwrap();
    journal
        .finish(&root, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    assert_eq!(journal.drain(|_| Ok(())).unwrap(), 1);
    let at = Utc::now();
    let late = SpanRecord {
        context: root
            .record
            .context
            .derived_child(&["loom.runtime.usage", "execution", "m"]),
        parent_span_id: Some(root.record.context.span_id.clone()),
        name: SpanName::RuntimeUsage,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes: Default::default(),
        events: Vec::new(),
        links: Vec::new(),
    };
    // The retire's critical section: the journal's own lock held, then its
    // path unlinked underneath before the lock is let go.
    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(journal.path())
        .unwrap();
    held.try_lock().unwrap();
    let writer = {
        let journal = journal.clone();
        std::thread::spawn(move || journal.append_completed(late))
    };
    // By now the writer has opened the path and is polling for the lock.
    std::thread::sleep(std::time::Duration::from_millis(200));
    // What the retire unlinks under its lock, in its order.
    std::fs::remove_file(journal.path()).unwrap();
    std::fs::remove_file(journal.path().with_extension("cursor")).unwrap();
    drop(held);
    writer.join().unwrap().unwrap();
    let journal = Journal::for_context(&sidecar);
    assert!(
        journal.path().exists(),
        "the late span must land in the journal at its path, not an unlinked inode"
    );
    assert_eq!(
        journal.drain(|_| Ok(())).unwrap(),
        1,
        "the next backfill must deliver the late span"
    );
}

#[test]
fn supervisor_transfer_and_legacy_creator_survive_worker_owner_changes() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("execution.json"));
    let span = start(&journal, &TraceContext::root(true));
    journal.set_owner(&span.record.context, 42).unwrap();
    let active = journal.active().unwrap().remove(0);
    assert_eq!(active.owner_pid, 42);
    assert_eq!(active.supervisor_pid, Some(std::process::id()));
    assert_eq!(active.supervisor_observed_at, span.owner_observed_at);
    let mut entries: Vec<serde_json::Value> = std::fs::read_to_string(journal.path())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let started = entries[0]["span"].as_object_mut().unwrap();
    started.remove("supervisor_pid");
    started.remove("supervisor_observed_at");
    std::fs::write(journal.path(), entries.iter().map(|e| format!("{e}\n")).collect::<String>())
        .unwrap();
    let legacy = journal.active().unwrap().remove(0);
    assert_eq!(legacy.owner_pid, 42);
    assert_eq!(legacy.supervisor_pid, Some(std::process::id()));
    assert_eq!(legacy.supervisor_observed_at, span.owner_observed_at);
    let before_adoption = Utc::now();
    journal.set_supervisor(&span.record.context, 43).unwrap();
    let adopted = Journal::for_context(&dir.path().join("execution.json"))
        .active()
        .unwrap()
        .remove(0);
    assert_eq!(adopted.owner_pid, 42);
    assert_eq!(adopted.supervisor_pid, Some(43));
    assert!(adopted.supervisor_observed_at.unwrap() >= before_adoption);
}
