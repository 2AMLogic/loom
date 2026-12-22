//! Tests for the script-invocation journal and its export pass (#17622).

#![allow(clippy::unwrap_used)]

use std::sync::Mutex;

use chrono::{DateTime, Duration, TimeZone, Utc};
use tempfile::tempdir;

use super::*;
use crate::telemetry::kinds::script_invocation::RECORDED_SCRIPTS;

/// A queue that admits at most `limit` backfill offers, then defers.
struct Sink {
    limit: usize,
    taken: Mutex<Vec<TelemetryEnvelope>>,
}

impl Sink {
    fn admitting(limit: usize) -> Self {
        Self {
            limit,
            taken: Mutex::new(Vec::new()),
        }
    }

    fn unbounded() -> Self {
        Self::admitting(usize::MAX)
    }

    fn taken(&self) -> Vec<TelemetryEnvelope> {
        self.taken.lock().unwrap().clone()
    }

    fn scripts(&self) -> Vec<String> {
        self.taken()
            .into_iter()
            .map(|envelope| match envelope.record {
                TelemetryRecord::ScriptInvocation(r) => r.script,
                other => panic!("unexpected kind {}", other.kind()),
            })
            .collect()
    }
}

impl QueueSink for Sink {
    fn offer(&self, envelope: TelemetryEnvelope) {
        self.taken.lock().unwrap().push(envelope);
    }

    fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()> {
        self.offer(envelope);
        Ok(())
    }

    fn offer_backfill(&self, envelope: TelemetryEnvelope) -> std::io::Result<Admission> {
        let mut taken = self.taken.lock().unwrap();
        if taken.len() >= self.limit {
            return Ok(Admission::Deferred);
        }
        taken.push(envelope);
        Ok(Admission::Admitted)
    }
}

fn at(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap()
}

fn run(dir: &Path, script: &str, when: DateTime<Utc>) -> ScriptInvocationRecord {
    let record = ScriptInvocationRecord::new(script, when).unwrap();
    assert!(matches!(append(dir, &record).unwrap(), Appended::Written(_)));
    record
}

#[test]
fn one_run_is_one_line_in_that_days_file() {
    let home = tempdir().unwrap();
    let dir = home.path().join("script-invocations");
    let record = run(&dir, "check-shutdown.sh", at(22, 9));

    let path = dir.join("invocations-2026-12-22.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.ends_with('\n'));
    let read: ScriptInvocationRecord = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(read, record);
    assert_eq!(read_records(&dir, None), vec![record]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700, "the journal directory is owner-only");
        assert_eq!(mode(&path), 0o600, "a day file is owner-only");
    }
}

#[test]
fn records_list_oldest_first_and_filter_by_script() {
    let dir = tempdir().unwrap();
    let late = run(dir.path(), "validate-roles.sh", at(22, 9));
    let early = run(dir.path(), "check-shutdown.sh", at(3, 9));
    let later = run(dir.path(), "check-shutdown.sh", at(22, 10));
    std::fs::write(dir.path().join("invocations-2026-12-10.jsonl"), "not json\n").unwrap();
    std::fs::write(dir.path().join("notes.txt"), "ignored\n").unwrap();

    assert_eq!(read_records(dir.path(), None), vec![early.clone(), late, later.clone()]);
    assert_eq!(read_records(dir.path(), Some("check-shutdown.sh")), vec![early, later]);
    assert!(read_records(dir.path(), Some("check-onidle-status.sh")).is_empty());
}

#[test]
fn a_full_day_file_takes_no_more_lines() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("invocations-2026-12-22.jsonl");
    std::fs::write(&path, vec![b'x'; usize::try_from(MAX_DAY_BYTES).unwrap()]).unwrap();

    let record = ScriptInvocationRecord::new("check-shutdown.sh", at(22, 9)).unwrap();
    assert_eq!(append(dir.path(), &record).unwrap(), Appended::DayFull(path.clone()));
    assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_DAY_BYTES);

    // The next day starts a new file.
    run(dir.path(), "check-shutdown.sh", at(23, 9));
    assert!(dir.path().join("invocations-2026-12-23.jsonl").exists());
}

#[test]
fn starting_a_new_day_removes_files_past_retention() {
    let dir = tempdir().unwrap();
    let today = at(22, 9);
    let expired = today - Duration::days(RETAIN_DAYS + 1);
    let kept = today - Duration::days(RETAIN_DAYS);
    run(dir.path(), "check-shutdown.sh", expired);
    run(dir.path(), "check-shutdown.sh", kept);
    std::fs::write(dir.path().join(CURSOR_FILE), "{}").unwrap();

    run(dir.path(), "check-shutdown.sh", today);

    let days: Vec<_> = day_files(dir.path())
        .into_iter()
        .map(|(day, _)| day)
        .collect();
    assert_eq!(days, vec![kept.date_naive(), today.date_naive()]);
    assert!(dir.path().join(CURSOR_FILE).exists(), "only day files are pruned");
}

#[test]
fn each_line_is_exported_once_as_this_hosts_envelope() {
    let dir = tempdir().unwrap();
    let first = run(dir.path(), "check-shutdown.sh", at(21, 9));
    let second = run(dir.path(), "validate-roles.sh", at(22, 9));
    let sink = Sink::unbounded();

    assert_eq!(export_pending(dir.path(), "host-a", &sink), 2);
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 0, "nothing is offered twice");

    let taken = sink.taken();
    assert_eq!(taken.len(), 2);
    for (envelope, record) in taken.iter().zip([&first, &second]) {
        assert_eq!(envelope.host_id, "host-a");
        assert_eq!(envelope.record.kind(), "script.invocation");
        assert_eq!(envelope.emitted_at, record.at, "stamped at the run, not the read");
        assert_eq!(envelope.record, TelemetryRecord::ScriptInvocation(record.clone()));
    }

    // A later run, on a day already read, is the only thing the next pass offers.
    let third = run(dir.path(), "check-shutdown.sh", at(21, 10));
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 1);
    assert_eq!(sink.taken()[2].record, TelemetryRecord::ScriptInvocation(third));
    // The journal itself is untouched by export.
    assert_eq!(read_records(dir.path(), None).len(), 3);
}

#[test]
fn a_reoffered_line_is_the_same_envelope() {
    let dir = tempdir().unwrap();
    run(dir.path(), "check-shutdown.sh", at(22, 9));
    let sink = Sink::unbounded();
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 1);
    // The daemon stopped before the cursor was saved.
    std::fs::remove_file(dir.path().join(CURSOR_FILE)).unwrap();
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 1);
    let taken = sink.taken();
    assert_eq!(taken[0], taken[1], "a replay reader can drop the duplicate");
}

#[test]
fn a_full_queue_defers_and_the_next_pass_resumes_there() {
    let dir = tempdir().unwrap();
    run(dir.path(), "check-shutdown.sh", at(21, 9));
    run(dir.path(), "validate-roles.sh", at(21, 10));
    run(dir.path(), "check-onidle-status.sh", at(22, 9));

    let tight = Sink::admitting(1);
    assert_eq!(export_pending(dir.path(), "host-a", &tight), 1);
    assert_eq!(tight.scripts(), ["check-shutdown.sh"]);

    let roomy = Sink::unbounded();
    assert_eq!(export_pending(dir.path(), "host-a", &roomy), 2);
    assert_eq!(roomy.scripts(), ["validate-roles.sh", "check-onidle-status.sh"]);
}

#[test]
fn lines_that_are_not_exportable_records_never_leave_the_host() {
    let dir = tempdir().unwrap();
    let good = run(dir.path(), "check-shutdown.sh", at(22, 9));
    let mut foreign = good.clone();
    foreign.script = "/home/someone/private.sh".into();
    let mut free_text = good.clone();
    free_text.invocation_id = "SENTINEL free text".into();
    let path = dir.path().join("invocations-2026-12-22.jsonl");
    let mut text = std::fs::read_to_string(&path).unwrap();
    for line in [
        serde_json::to_string(&foreign).unwrap(),
        serde_json::to_string(&free_text).unwrap(),
        "not json at all".to_string(),
        String::new(),
    ] {
        text.push_str(&line);
        text.push('\n');
    }
    std::fs::write(&path, text).unwrap();
    let after = run(dir.path(), "validate-roles.sh", at(22, 10));

    let sink = Sink::unbounded();
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 2);
    let records: Vec<_> = sink.taken().into_iter().map(|e| e.record).collect();
    assert_eq!(
        records,
        [
            TelemetryRecord::ScriptInvocation(good),
            TelemetryRecord::ScriptInvocation(after)
        ]
    );
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 0, "the bad lines are passed over");
}

#[test]
fn a_line_still_being_written_waits_for_its_newline() {
    let dir = tempdir().unwrap();
    let record = ScriptInvocationRecord::new("check-shutdown.sh", at(22, 9)).unwrap();
    let path = dir.path().join("invocations-2026-12-22.jsonl");
    let line = serde_json::to_string(&record).unwrap();
    let (head, tail) = line.split_at(line.len() / 2);
    std::fs::write(&path, head).unwrap();

    let sink = Sink::unbounded();
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 0);
    std::fs::write(&path, format!("{head}{tail}\n")).unwrap();
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 1);
    assert_eq!(sink.taken()[0].record, TelemetryRecord::ScriptInvocation(record));
}

#[test]
fn a_replaced_day_file_is_read_from_its_start() {
    let dir = tempdir().unwrap();
    run(dir.path(), "check-shutdown.sh", at(22, 9));
    run(dir.path(), "check-shutdown.sh", at(22, 10));
    let sink = Sink::unbounded();
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 2);

    let path = dir.path().join("invocations-2026-12-22.jsonl");
    std::fs::remove_file(&path).unwrap();
    let fresh = run(dir.path(), "validate-roles.sh", at(22, 11));
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 1);
    assert_eq!(sink.taken()[2].record, TelemetryRecord::ScriptInvocation(fresh));
}

/// A journal the daemon cannot keep a cursor for would be re-offered whole on
/// every pass. The cursor file is made a directory so the save fails for any
/// user, root included.
#[test]
fn nothing_is_offered_when_the_cursor_cannot_be_saved() {
    let dir = tempdir().unwrap();
    run(dir.path(), "check-shutdown.sh", at(22, 9));
    std::fs::create_dir(dir.path().join(CURSOR_FILE)).unwrap();
    std::fs::write(dir.path().join(CURSOR_FILE).join("keep"), "").unwrap();

    let sink = Sink::unbounded();
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 0);
    assert_eq!(export_pending(dir.path(), "host-a", &sink), 0);
    assert!(sink.taken().is_empty());
}

#[test]
fn a_missing_or_empty_journal_exports_nothing_and_creates_nothing() {
    let home = tempdir().unwrap();
    let dir = home.path().join("script-invocations");
    let sink = Sink::unbounded();
    assert_eq!(export_pending(&dir, "host-a", &sink), 0);
    assert!(!dir.exists(), "the export pass never creates the journal");

    std::fs::create_dir(&dir).unwrap();
    assert_eq!(export_pending(&dir, "host-a", &sink), 0);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "and writes no cursor for nothing");
}

/// The unit-test build has no home fallback, so no test here (or in the
/// backfill pass's own tests) can reach a developer's real journal.
#[test]
#[serial_test::serial]
fn the_journal_directory_comes_from_the_environment_only_under_test() {
    let saved = std::env::var_os(JOURNAL_DIR_ENV);
    std::env::remove_var(JOURNAL_DIR_ENV);
    assert_eq!(journal_dir(), None);
    std::env::set_var(JOURNAL_DIR_ENV, "  ");
    assert_eq!(journal_dir(), None, "blank counts as unset");
    assert!(!recording_disabled());
    std::env::set_var(JOURNAL_DIR_ENV, "/somewhere/else");
    assert_eq!(journal_dir(), Some(PathBuf::from("/somewhere/else")));
    assert!(!recording_disabled());
    // `off` and `0` turn recording off: no directory, so no record, no list
    // and no export.
    for off in ["off", "OFF", " off ", "0"] {
        std::env::set_var(JOURNAL_DIR_ENV, off);
        assert!(recording_disabled(), "{off:?} turns recording off");
        assert_eq!(journal_dir(), None);
        let sink = Sink::unbounded();
        assert_eq!(export_host_journal(&sink), 0);
    }
    // A directory that merely starts like the switch is a directory.
    std::env::set_var(JOURNAL_DIR_ENV, "offsite");
    assert_eq!(journal_dir(), Some(PathBuf::from("offsite")));
    match saved {
        Some(value) => std::env::set_var(JOURNAL_DIR_ENV, value),
        None => std::env::remove_var(JOURNAL_DIR_ENV),
    }
}

/// The daemon side, end to end: the collector's backfill pass (which runs only
/// while export is enabled) offers this host's journal to a real export queue,
/// once per pass however many workspace roots the daemon manages.
#[tokio::test]
#[serial_test::serial]
async fn the_daemons_backfill_pass_exports_the_host_journal_once() {
    use crate::observability::backfill::run_backfill_pass_all;
    use crate::observability::queue::DurableQueue;
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let journal = dir.path().join("journal");
    let record = run(&journal, "check-shutdown.sh", at(22, 9));
    let primary = dir.path().join("primary");
    let sibling = dir.path().join("sibling");
    std::fs::create_dir_all(&primary).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let pool = crate::workspace_pool::WorkspacePool::new(
        Arc::new(crate::event_bus::EventBus::new()),
        tokio::runtime::Handle::current(),
    );
    let registry = crate::sweep_registry::SweepRegistry::new(
        crate::sweep_registry::SweepRegistryConfig::new(sibling.clone()),
    );
    pool.seed(sibling, Arc::new(Mutex::new(registry)));
    let queue = DurableQueue::open(dir.path().join("queue.jsonl"), 10);

    let saved = std::env::var_os(JOURNAL_DIR_ENV);
    std::env::set_var(JOURNAL_DIR_ENV, &journal);
    let first = run_backfill_pass_all(&primary, &pool, &queue);
    let second = run_backfill_pass_all(&primary, &pool, &queue);
    // Recording switched off stops the export too.
    run(&journal, "validate-roles.sh", at(22, 10));
    std::env::set_var(JOURNAL_DIR_ENV, "off");
    let while_off = run_backfill_pass_all(&primary, &pool, &queue);
    match saved {
        Some(value) => std::env::set_var(JOURNAL_DIR_ENV, value),
        None => std::env::remove_var(JOURNAL_DIR_ENV),
    }

    assert_eq!(first, 1, "two roots, one host journal, one record");
    assert_eq!(second, 0);
    assert_eq!(while_off, 0);
    let queued = queue.peek_batch(10);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].record, TelemetryRecord::ScriptInvocation(record));
    assert_eq!(queued[0].host_id, crate::host_identity::host_identity());
}

/// The closed set and the shipped scripts name each other: every recorded
/// script calls the helper exactly once with its own basename, and no other
/// shipped script calls it. Widening the set is then a reviewed edit on both
/// sides (#17622 scopes it to these four).
#[test]
fn the_recorded_set_is_exactly_the_scripts_that_call_the_helper() {
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
    let mut callers = Vec::new();
    for entry in std::fs::read_dir(&scripts).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("sh") {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let body = std::fs::read_to_string(&path).unwrap();
        let calls: Vec<&str> = body
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter(|line| line.contains("loom_record_script_invocation "))
            .collect();
        if calls.is_empty() {
            continue;
        }
        assert_eq!(calls.len(), 1, "{name} records its run once: {calls:?}");
        assert!(
            calls[0].contains(&format!("loom_record_script_invocation \"{name}\"")),
            "{name} must record under its own shipped basename: {}",
            calls[0]
        );
        callers.push(name);
    }
    callers.sort();
    let mut recorded: Vec<String> = RECORDED_SCRIPTS.iter().map(ToString::to_string).collect();
    recorded.sort();
    assert_eq!(callers, recorded);
}
