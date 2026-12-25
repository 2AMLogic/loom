//! Tests for the host-local script invocation journal (#17622).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{Duration, TimeZone};
use tempfile::tempdir;

use super::*;

fn at(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap()
}

fn run(dir: &Path, script: &str, when: DateTime<Utc>) -> ScriptInvocationRecord {
    let record = ScriptInvocationRecord::new(script, when).unwrap();
    assert!(matches!(append(dir, &record).unwrap(), Appended::Written(_)));
    record
}

#[test]
fn recording_accepts_only_shipped_basenames() {
    let when = at(22, 9);
    for name in RECORDED_SCRIPTS {
        assert_eq!(ScriptInvocationRecord::new(name, when).unwrap().script, *name);
    }
    for name in [
        "",
        "worktree.sh",
        "./check-shutdown.sh",
        "/tmp/check-shutdown.sh",
        "check-shutdown.sh --secret",
        "CHECK-SHUTDOWN.SH",
    ] {
        assert!(ScriptInvocationRecord::new(name, when).is_none(), "{name:?}");
    }
}

#[test]
fn simultaneous_runs_have_distinct_ids() {
    let dir = tempdir().unwrap();
    let first = run(dir.path(), "check-shutdown.sh", at(22, 9));
    let second = run(dir.path(), "check-shutdown.sh", at(22, 9));
    assert_ne!(first.invocation_id, second.invocation_id);
    assert_eq!(read_records(dir.path(), None), vec![first, second]);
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
    std::fs::write(dir.path().join("notes.txt"), "{}").unwrap();

    run(dir.path(), "check-shutdown.sh", today);

    let days: Vec<_> = day_files(dir.path())
        .into_iter()
        .map(|(day, _)| day)
        .collect();
    assert_eq!(days, vec![kept.date_naive(), today.date_naive()]);
    assert!(dir.path().join("notes.txt").exists(), "only day files are pruned");
}

#[test]
fn directory_override_and_recording_switch() {
    for off in ["off", "OFF", " off ", "0"] {
        assert_eq!(journal_dir(Some(off)).unwrap(), None);
    }
    for path in ["/somewhere/else", "offsite"] {
        assert_eq!(journal_dir(Some(path)).unwrap(), Some(PathBuf::from(path)));
    }
}

#[tokio::test]
#[serial_test::serial]
async fn backfill_leaves_operator_script_invocations_on_the_host() {
    use crate::env_test_support::EnvGuard;
    use crate::observability::{backfill::run_backfill_pass_all, queue::DurableQueue};

    let dir = tempdir().unwrap();
    let journal = dir.path().join("journal");
    let _env = EnvGuard::set(JOURNAL_DIR_ENV, &journal);
    let record = run(&journal, "check-shutdown.sh", at(22, 9));
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let pool = crate::workspace_pool::WorkspacePool::new(
        Arc::new(crate::event_bus::EventBus::new()),
        tokio::runtime::Handle::current(),
    );
    let queue = DurableQueue::open(dir.path().join("queue.jsonl"), 10);

    assert_eq!(run_backfill_pass_all(&workspace, &pool, &queue), 0);
    assert!(queue.peek_batch(10).is_empty());
    assert_eq!(read_records(&journal, None), vec![record]);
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
