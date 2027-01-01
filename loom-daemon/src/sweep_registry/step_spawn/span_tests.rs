//! A step's `loom.sweep` span is closed by its end, with its real outcome
//! (#12253).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::observability::lifecycle::roll_interruption::{note_stopped, RollDisposition};
use crate::sweep_registry::test_support::fixture_registry;
use crate::sweep_registry::{SweepInfo, SweepKind};
use crate::telemetry::trace::{
    journal::Journal, store::TraceStore, SpanName, SpanRecord, SpanStatus,
};
use chrono::Utc;
use std::process::Command;

fn line(class: StepOutcomeClass) -> StepOutcomeLine {
    StepOutcomeLine {
        role: "judge".into(),
        target: 7,
        class,
        reason: "r".into(),
    }
}

fn close_of(end: StepEnd, line: Option<&StepOutcomeLine>) -> (String, TraceAttributes) {
    let outcome = super::super::capture::tick_outcome(StepRole::Judge, end, line);
    sweep_close(
        end,
        line,
        &outcome,
        StepRole::Judge,
        None,
        Some("opus"),
        None,
        None,
        None,
        false,
        None,
        None,
        None,
        None,
        None,
    )
}

/// #12957: a sized step's close carries its points; an unsized one has no
/// attribute, never `0`.
#[test]
fn a_sized_steps_close_carries_its_story_points() {
    let outcome = super::super::capture::tick_outcome(StepRole::Judge, StepEnd::TimedOut, None);
    let close = |points| {
        sweep_close(
            StepEnd::TimedOut,
            None,
            &outcome,
            StepRole::Judge,
            None,
            None,
            None,
            points,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .1
    };
    assert_eq!(close(Some(13))["loom.story_points"], "13");
    assert!(!close(None).contains_key("loom.story_points"));
}

#[test]
fn a_clean_exit_closes_as_success_with_its_role_and_exit_code() {
    let (result, close) = close_of(StepEnd::Exited(Some(0)), None);
    assert_eq!(result, "success");
    assert_eq!(close["loom.role"], "judge");
    assert_eq!(close["loom.exit_code"], "0");
    assert_eq!(close["loom.configured_model"], "opus");
    assert!(!close.contains_key("loom.effort"), "an unknown effort is absent");
    assert!(!close.contains_key("loom.failure_class"));
}

/// #14168: the step's own word on its work rides the close — class and
/// reason for a parsed line, and `none` with no reason when the step wrote
/// no parseable line, so "no outcome" is countable rather than an absence.
#[test]
fn a_close_carries_the_steps_outcome_class_and_reason() {
    let verdict = line(StepOutcomeClass::Verdict);
    let (_, with_line) = close_of(StepEnd::Exited(Some(0)), Some(&verdict));
    assert_eq!(with_line["loom.step.outcome.class"], "verdict");
    assert_eq!(with_line["loom.step.outcome.reason"], "r");
    let (_, without) = close_of(StepEnd::Exited(Some(0)), None);
    assert_eq!(without["loom.step.outcome.class"], "none");
    assert!(
        !without.contains_key("loom.step.outcome.reason"),
        "no line, no reason: the absence is not a fabricated empty token"
    );
}

/// #14168: the registry's runtime for the step rides the close, so
/// "outcomes by runtime, model and role" is one query over the span. An
/// unknown runtime is absent, never a fabricated name.
#[test]
fn a_close_carries_the_runtime_that_ran_the_step() {
    let outcome = super::super::capture::tick_outcome(StepRole::Judge, StepEnd::TimedOut, None);
    let close = |runtime| {
        sweep_close(
            StepEnd::TimedOut,
            None,
            &outcome,
            StepRole::Judge,
            runtime,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .1
    };
    assert_eq!(close(Some("codex"))["loom.runtime"], "codex");
    assert!(!close(None).contains_key("loom.runtime"));
    assert!(!close(Some("")).contains_key("loom.runtime"));
}

#[test]
fn every_failed_end_names_its_class() {
    let failed = line(StepOutcomeClass::Failed);
    let verdict = line(StepOutcomeClass::Verdict);
    for (end, line, class, code) in [
        (StepEnd::TimedOut, None, "timeout-ceiling", None),
        (StepEnd::Cancelled, Some(&verdict), "cancelled", None),
        (StepEnd::Exited(Some(0)), Some(&failed), "step-outcome-failed", Some("0")),
        (StepEnd::Exited(Some(3)), None, "exit-3", Some("3")),
        (StepEnd::Exited(None), None, "exit-unobserved", None),
    ] {
        let (result, close) = close_of(end, line);
        assert_eq!(result, "failure", "{end:?}");
        assert_eq!(close["loom.failure_class"], class, "{end:?}");
        assert_eq!(close.get("loom.exit_code").map(String::as_str), code, "{end:?}");
        assert!(!close["loom.status_message"].is_empty(), "{end:?}");
    }
}

#[test]
fn an_exit_with_unknown_status_and_an_outcome_line_is_a_success() {
    let verdict = line(StepOutcomeClass::Verdict);
    let (result, close) = close_of(StepEnd::Exited(None), Some(&verdict));
    assert_eq!(result, "success");
    assert!(!close.contains_key("loom.exit_code"));
}

fn traced(root: &Path) {
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::write(
        root.join(".loom/config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
    )
    .unwrap();
}

fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

fn insert_step(reg: &mut SweepRegistry, item: u32, role: StepRole, pid: u32) -> String {
    let sweep_id = format!("step-{role}-{item}-1");
    reg.entries.insert(
        sweep_id.clone(),
        SweepInfo {
            model: Some("opus".into()),
            effort: Some("high".into()),
            ..SweepInfo::test_fixture(
                sweep_id.clone(),
                SweepKind::Step { item, role },
                pid,
                reg.compute_step_log_path(item, role),
            )
        },
    );
    sweep_id
}

/// Open the step's `loom.sweep` root as the spawn path does, owned by `pid`.
fn open_sweep_span(root: &Path, sweep_id: &str, pid: u32) -> Journal {
    let span = lifecycle::begin(
        root,
        sweep_id,
        SpanName::Sweep,
        lifecycle::attributes(&[("loom.sweep_id", sweep_id)]),
    )
    .expect("tracing is on");
    drop(span);
    lifecycle::child_spawned(root, sweep_id, pid);
    Journal::for_context(&TraceStore::new(root).path(root, sweep_id))
}

fn drained(journal: &Journal) -> Vec<SpanRecord> {
    let mut spans = Vec::new();
    journal
        .drain(|s| {
            spans.push(s);
            Ok(())
        })
        .unwrap();
    spans
}

#[test]
fn a_steps_end_closes_its_sweep_span_with_the_real_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    traced(dir.path());
    let pid = dead_pid();
    let id = insert_step(&mut reg, 12_253, StepRole::Judge, pid);
    let journal = open_sweep_span(dir.path(), &id, pid);
    assert_eq!(journal.active().unwrap().len(), 1);

    reg.end_step(&id, 12_253, StepRole::Judge, Utc::now(), StepEnd::Exited(Some(0)), None);

    assert!(journal.active().unwrap().is_empty(), "the step's end closed the span");
    let spans = drained(&journal);
    assert_eq!(spans.len(), 1);
    let sweep = &spans[0];
    assert_eq!(sweep.name, SpanName::Sweep);
    assert_eq!(sweep.status, SpanStatus::Ok);
    assert_eq!(sweep.attributes["loom.result"], "success");
    assert_eq!(sweep.attributes["loom.role"], "judge");
    assert_eq!(sweep.attributes["loom.configured_model"], "opus");
    assert_eq!(sweep.attributes["loom.effort"], "high");
    assert!(!sweep.attributes.contains_key("loom.recovered"));
    assert_ne!(sweep.attributes["loom.result"], "process_lost");
    assert!(!sweep.attributes.contains_key("loom.story_points"), "an unsized step");
}

/// #12957: the points the step was spawned with reach its `loom.sweep` close
/// through the registry, past the export allowlist.
#[test]
fn a_sized_steps_end_closes_its_sweep_span_with_its_points() {
    let dir = tempfile::tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    traced(dir.path());
    let pid = dead_pid();
    let id = insert_step(&mut reg, 12_957, StepRole::Doctor, pid);
    reg.step_points.insert(id.clone(), 8);
    let journal = open_sweep_span(dir.path(), &id, pid);

    reg.end_step(&id, 12_957, StepRole::Doctor, Utc::now(), StepEnd::Exited(Some(0)), None);

    let spans = drained(&journal);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].attributes["loom.story_points"], "8");
}

#[test]
fn a_failed_step_closes_as_failure_with_its_class() {
    let dir = tempfile::tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    traced(dir.path());
    let pid = dead_pid();
    let id = insert_step(&mut reg, 12_254, StepRole::Builder, pid);
    let journal = open_sweep_span(dir.path(), &id, pid);

    reg.end_step(&id, 12_254, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(2)), None);

    let spans = drained(&journal);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].status, SpanStatus::Error);
    assert_eq!(spans[0].attributes["loom.result"], "failure");
    assert_eq!(spans[0].attributes["loom.failure_class"], "exit-2");
    assert_eq!(spans[0].attributes["loom.exit_code"], "2");
}

#[test]
fn a_step_a_roll_stopped_closes_as_interrupted_by_roll() {
    let dir = tempfile::tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    traced(dir.path());
    let pid = dead_pid();
    let id = insert_step(&mut reg, 12_255, StepRole::Doctor, pid);
    let journal = open_sweep_span(dir.path(), &id, pid);
    note_stopped(Some(pid), "item-12255", RollDisposition::Paused);

    reg.end_step(&id, 12_255, StepRole::Doctor, Utc::now(), StepEnd::Cancelled, None);

    let spans = drained(&journal);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].status, SpanStatus::Unset);
    assert_eq!(spans[0].attributes["loom.result"], "interrupted_by_roll");
    assert!(!spans[0].attributes.contains_key("loom.failure_class"));
}

/// Open the step's `loom.sweep` root plus the `loom.phase` / `loom.role_attempt`
/// that `sweep-checkpoint begin` leaves open under it (#14407).
fn open_step_with_attempt(root: &Path, sweep_id: &str, pid: u32, role: &str) -> Journal {
    let span = lifecycle::begin(
        root,
        sweep_id,
        SpanName::Sweep,
        lifecycle::attributes(&[("loom.sweep_id", sweep_id)]),
    )
    .expect("tracing is on");
    let attrs = lifecycle::attributes(&[
        ("loom.role", role),
        ("loom.timing_source", lifecycle::CHECKPOINT_BEGIN_SOURCE),
    ]);
    let phase = span.child(SpanName::Phase, attrs.clone()).unwrap();
    phase.child(SpanName::RoleAttempt, attrs).unwrap();
    drop(span);
    lifecycle::child_spawned(root, sweep_id, pid);
    Journal::for_context(&TraceStore::new(root).path(root, sweep_id))
}

/// Both recovery paths must bind the persisted handle to the exact launch,
/// even though a reconstructed registry has no in-memory session ledger.
#[test]
#[serial_test::serial]
fn reconstruct_preserves_claude_session_on_step_attempt_and_run() {
    use crate::observability::lifecycle::role_session::{SESSION_ID, SESSION_STORE, SPAN_MARKER};
    use crate::sweep_registry::resume_handle::ResumeHandle;

    const ID: &str = "823a1f28-c723-4ee6-9524-1295b54dc71d";
    for role in [StepRole::Doctor, StepRole::Curator] {
        for live_at_restart in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let (mut registry, _) = fixture_registry(root);
            traced(root);
            let _config = crate::env_test_support::EnvGuard::set("CLAUDE_CONFIG_DIR", root);
            let projects = root.join("projects/test");
            std::fs::create_dir_all(&projects).unwrap();
            std::fs::write(projects.join(format!("{ID}.jsonl")), "").unwrap();

            let mut child = Command::new("cat")
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let item = 16652;
            let sweep_id = format!("step-{role}-{item}-1");
            let mut owner = LockOwner::new(item, child.id(), sweep_id.as_str());
            owner.resume_handle = Some(ResumeHandle {
                runtime: "claude".into(),
                session_id: Some(ID.into()),
                resume_count: 1,
                ..Default::default()
            });
            let ns = if role.acts_on_pr() { "pr" } else { "issue" };
            let lock = registry.config.locks_dir().join(format!("{ns}-{item}"));
            std::fs::create_dir_all(&lock).unwrap();
            std::fs::write(lock.join("owner.json"), serde_json::to_vec(&owner).unwrap()).unwrap();

            let journal = open_step_with_attempt(root, &sweep_id, child.id(), role.role_name());
            let attempt = journal
                .active()
                .unwrap()
                .into_iter()
                .find(|s| s.record.name == SpanName::RoleAttempt)
                .unwrap()
                .record
                .context;
            let run = journal
                .start(
                    attempt.child(),
                    Some(&attempt),
                    SpanName::RuntimeRun,
                    Utc::now(),
                    lifecycle::attributes(&[("loom.runtime", "claude")]),
                )
                .unwrap();
            let log = registry.compute_step_log_path(item, role);
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            let traceparent = run.record.context.traceparent();
            let dispatch = format!(
                "==== loom-daemon dispatch: t sweep_id={sweep_id} item={item} step={role} ====\n\
                 {SPAN_MARKER}{traceparent}\n# LOOM_CLI_START runtime=claude\n"
            );
            std::fs::write(log, dispatch).unwrap();

            if live_at_restart {
                assert_eq!(registry.reconstruct().unwrap(), 1);
            }
            // wait() closes the child's stdin, allowing cat to exit.
            assert!(child.wait().unwrap().success());
            if live_at_restart {
                assert_eq!(registry.reap_once(), 1);
            } else {
                assert_eq!(registry.reconstruct().unwrap(), 0);
            }
            assert!(!lock.exists());
            let spans = drained(&journal);
            for name in [SpanName::RuntimeRun, SpanName::RoleAttempt] {
                let span = spans.iter().find(|s| s.name == name).unwrap();
                assert_eq!(
                    span.attributes.get(SESSION_ID).map(String::as_str),
                    Some(ID),
                    "{role} {name:?} live_at_restart={live_at_restart}"
                );
                assert_eq!(
                    span.attributes.get(SESSION_STORE).map(String::as_str),
                    Some("claude-projects")
                );
            }
        }
    }
}

/// #14407: a step-dispatched attempt on codex whose end was observed carries
/// the step's result and runtime on its attempt and phase, not `exit_unobserved`.
#[test]
fn a_steps_end_gives_its_attempt_and_phase_the_result_and_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    traced(dir.path());
    let pid = dead_pid();
    let id = insert_step(&mut reg, 14_407, StepRole::Builder, pid);
    reg.entries.get_mut(&id).unwrap().runtime = "codex".into();
    let journal = open_step_with_attempt(dir.path(), &id, pid, "builder");
    assert_eq!(journal.active().unwrap().len(), 3);

    reg.end_step(&id, 14_407, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(2)), None);

    assert!(journal.active().unwrap().is_empty());
    let spans = drained(&journal);
    let sweep = spans.iter().find(|s| s.name == SpanName::Sweep).unwrap();
    assert_eq!(sweep.attributes[lifecycle::FAILURE_CLASS], "exit-2");
    for name in [SpanName::RoleAttempt, SpanName::Phase] {
        let s = spans.iter().find(|s| s.name == name).unwrap();
        assert_eq!(s.attributes["loom.result"], sweep.attributes["loom.result"], "{name:?}");
        assert_eq!(s.attributes["loom.result"], "failure", "{name:?}");
        assert_eq!(s.attributes["loom.runtime"], "codex", "{name:?}");
        assert_eq!(s.attributes["loom.engine"], "codex", "{name:?}");
        assert_eq!(s.attributes["loom.timing_source"], "terminal_observed", "{name:?}");
        assert_eq!(
            s.attributes.get(lifecycle::FAILURE_CLASS),
            (name == SpanName::RoleAttempt).then_some(&sweep.attributes[lifecycle::FAILURE_CLASS]),
            "{name:?}"
        );
    }
}

#[test]
fn an_observed_failure_class_does_not_require_a_known_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    traced(dir.path());
    let pid = dead_pid();
    let id = insert_step(&mut reg, 14_737, StepRole::Judge, pid);
    reg.entries.get_mut(&id).unwrap().runtime = "unknown".into();
    let journal = open_step_with_attempt(dir.path(), &id, pid, "judge");

    reg.end_step(&id, 14_737, StepRole::Judge, Utc::now(), StepEnd::Exited(Some(2)), None);

    let spans = drained(&journal);
    let attempt = spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap();
    assert_eq!(attempt.attributes["loom.result"], "failure");
    assert_eq!(
        attempt
            .attributes
            .get(lifecycle::FAILURE_CLASS)
            .map(String::as_str),
        Some("exit-2")
    );
    assert!(!attempt.attributes.contains_key("loom.runtime"));
    assert!(!attempt.attributes.contains_key("loom.engine"));
}

/// #14407: a registry entry with no known runtime stamps none (never guessed),
/// and a step a roll stopped was not observed to end, so it stays unobserved.
#[test]
fn an_unknown_runtime_is_not_stamped_and_a_roll_stopped_step_stays_unobserved() {
    let dir = tempfile::tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    traced(dir.path());
    let pid = dead_pid();
    let id = insert_step(&mut reg, 14_408, StepRole::Judge, pid);
    let journal = open_step_with_attempt(dir.path(), &id, pid, "judge");
    reg.end_step(&id, 14_408, StepRole::Judge, Utc::now(), StepEnd::Exited(Some(0)), None);
    let spans = drained(&journal);
    let attempt = spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap();
    assert_eq!(attempt.attributes["loom.result"], "success");
    assert!(!attempt.attributes.contains_key("loom.runtime"));
    assert!(!attempt.attributes.contains_key(lifecycle::FAILURE_CLASS));

    let pid = dead_pid();
    let id = insert_step(&mut reg, 14_409, StepRole::Doctor, pid);
    reg.entries.get_mut(&id).unwrap().runtime = "codex".into();
    let journal = open_step_with_attempt(dir.path(), &id, pid, "doctor");
    note_stopped(Some(pid), "item-14409", RollDisposition::Paused);
    reg.end_step(&id, 14_409, StepRole::Doctor, Utc::now(), StepEnd::Cancelled, None);
    let spans = drained(&journal);
    for name in [SpanName::RoleAttempt, SpanName::Phase] {
        let s = spans.iter().find(|s| s.name == name).unwrap();
        assert_eq!(s.attributes["loom.result"], "exit_unobserved", "{name:?}");
        assert!(!s.attributes.contains_key("loom.runtime"), "{name:?}");
        assert!(!s.attributes.contains_key(lifecycle::FAILURE_CLASS), "{name:?}");
    }
}

fn write_lock(root: &Path, dir: &str, item: u32, sweep_id: &str, pid: u32, pgid: Option<u32>) {
    let lock = root.join(".loom/locks").join(dir);
    std::fs::create_dir_all(&lock).unwrap();
    let mut owner = LockOwner::new(item, pid, sweep_id);
    owner.pgid = pgid;
    std::fs::write(lock.join("owner.json"), serde_json::to_string(&owner).unwrap()).unwrap();
}

#[test]
fn a_step_runs_while_its_lock_names_it_and_its_leader_lives() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let me = std::process::id();
    write_lock(root, "pr-41", 41, "step-judge-41-1", me, None);
    write_lock(root, "issue-40", 40, "step-builder-40-1", me, None);
    assert!(step_still_running(root, "step-judge-41-1"));
    assert!(step_still_running(root, "step-builder-40-1"));
    // A PR step's lock is `pr-<N>`; another sweep's lock is not this step's.
    assert!(!step_still_running(root, "step-judge-40-1"));
    assert!(!step_still_running(root, "step-builder-40-2"));
    // Not a step, or no lock at all.
    assert!(!step_still_running(root, "sweep-issue-40-1"));
    assert!(!step_still_running(root, "step-curator-99-1"));
}

#[cfg(unix)]
#[test]
fn a_step_with_a_dead_leader_runs_only_while_its_group_has_members() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let dead = dead_pid();
    write_lock(root, "issue-42", 42, "step-builder-42-1", dead, None);
    assert!(!step_still_running(root, "step-builder-42-1"), "the step is gone");

    // A dead leader whose group still has a member: a wrapper retry still
    // running the session after the leader exited.
    let mut leader = Command::new("sh")
        .args(["-c", "sleep 30 >/dev/null 2>&1 & exit 0"])
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id();
    leader.wait().unwrap();
    write_lock(root, "issue-43", 43, "step-builder-43-1", pgid, Some(pgid));
    assert!(step_still_running(root, "step-builder-43-1"));
    // SAFETY: `pgid` is the group this test just created; signal 9 to it.
    unsafe { libc::kill(-i32::try_from(pgid).unwrap(), libc::SIGKILL) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while step_still_running(root, "step-builder-43-1") && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!step_still_running(root, "step-builder-43-1"), "the group is gone");
}

/// #13169: a Builder step's close names the PR it opened; absent otherwise.
#[test]
fn a_close_carries_the_pr_number_only_when_one_is_known() {
    let outcome =
        super::super::capture::tick_outcome(StepRole::Builder, StepEnd::Exited(Some(0)), None);
    let close = |pr| {
        sweep_close(
            StepEnd::Exited(Some(0)),
            None,
            &outcome,
            StepRole::Builder,
            None,
            None,
            None,
            None,
            pr,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .1
    };
    assert_eq!(close(Some(99))["loom.pr_number"], "99");
    assert!(!close(None).contains_key("loom.pr_number"));
}

/// #13521: a clean-exit Builder step with no outcome line closes as
/// `no-outcome-line-pr-opened` when it opened a PR, and as `no-outcome-line`
/// when none is known (an unreadable PR fails closed to the old class).
#[test]
fn a_builder_with_no_line_splits_by_whether_it_opened_a_pr() {
    let outcome =
        super::super::capture::tick_outcome(StepRole::Builder, StepEnd::Exited(Some(0)), None);
    assert!(matches!(outcome, RoleTickOutcome::Failure(_)), "tick outcome is unchanged");
    let class = |pr| {
        sweep_close(
            StepEnd::Exited(Some(0)),
            None,
            &outcome,
            StepRole::Builder,
            None,
            None,
            None,
            None,
            pr,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .1[lifecycle::FAILURE_CLASS]
            .clone()
    };
    assert_eq!(class(Some(7)), "no-outcome-line-pr-opened");
    assert_eq!(class(None), "no-outcome-line");
}

/// #13521: a clean-exit Builder step with no outcome line and no PR closes
/// as `no-outcome-line-length-capped` when the harness ended its run on the
/// model's output-length cap, and as `no-outcome-line` otherwise. A PR known
/// keeps its own class: delivered work is the stronger fact. No outcome
/// stays countable either way, and the exit code still rides the close.
#[test]
fn a_builder_with_no_line_splits_by_a_length_capped_run() {
    let outcome =
        super::super::capture::tick_outcome(StepRole::Builder, StepEnd::Exited(Some(0)), None);
    assert!(matches!(outcome, RoleTickOutcome::Failure(_)), "tick outcome is unchanged");
    let class = |pr, capped| {
        sweep_close(
            StepEnd::Exited(Some(0)),
            None,
            &outcome,
            StepRole::Builder,
            Some("opencode"),
            None,
            None,
            None,
            pr,
            capped,
            None,
            None,
            None,
            None,
            None,
        )
        .1
    };
    let capped = class(None, true);
    assert_eq!(capped[lifecycle::FAILURE_CLASS], "no-outcome-line-length-capped");
    assert_eq!(capped[lifecycle::EXIT_CODE], "0");
    assert_eq!(capped["loom.step.outcome.class"], "none");
    assert_eq!(class(None, false)[lifecycle::FAILURE_CLASS], "no-outcome-line");
    assert_eq!(class(Some(7), true)[lifecycle::FAILURE_CLASS], "no-outcome-line-pr-opened");
}

/// #13966: a step whose provider feedback said its api-key seat was
/// exhausted closes as `provider-exhausted`, not its exit shape — unless it
/// was cancelled, where the operator's own act stays the class. #16599: a
/// step whose launch ended on a rate limit closes as `rate-limited`, with
/// the same precedence, and the exit code still rides `exit_code`.
#[test]
fn a_provider_exhausted_step_closes_as_provider_exhausted() {
    use ProviderRefusal::{Exhausted, RateLimited};
    let outcome = RoleTickOutcome::Failure("step exited 1".to_string());
    let close = |end, refused| {
        sweep_close(
            end,
            None,
            &outcome,
            StepRole::Builder,
            None,
            None,
            None,
            None,
            None,
            false,
            refused,
            None,
            None,
            None,
            None,
        )
        .1
    };
    let class = |end, refused| close(end, refused)[lifecycle::FAILURE_CLASS].clone();
    assert_eq!(class(StepEnd::Exited(Some(1)), Some(Exhausted)), "provider-exhausted");
    assert_eq!(class(StepEnd::Exited(Some(1)), None), "exit-1");
    assert_eq!(class(StepEnd::Cancelled, Some(Exhausted)), "cancelled");
    // A step that hit the limit and then hung to its timeout: the exhaustion
    // wins here as it does on `role_tick.outcome` (`capture::step_failure`).
    assert_eq!(class(StepEnd::TimedOut, Some(Exhausted)), "provider-exhausted");
    assert_eq!(class(StepEnd::TimedOut, None), "timeout-ceiling");

    // #16599: the same shape for a launch that ended on a rate limit, before
    // any model step (exit 1 at once) or after useful work (a Builder that
    // made edits first — the end is the same).
    assert_eq!(class(StepEnd::Exited(Some(1)), Some(RateLimited)), "rate-limited");
    assert_eq!(class(StepEnd::TimedOut, Some(RateLimited)), "rate-limited");
    assert_eq!(class(StepEnd::Cancelled, Some(RateLimited)), "cancelled");
    assert_eq!(close(StepEnd::Exited(Some(1)), Some(RateLimited))[lifecycle::EXIT_CODE], "1");
    // The two refusals are distinct classes, each carrying its exit code.
    let exhausted = close(StepEnd::Exited(Some(1)), Some(Exhausted));
    let limited = close(StepEnd::Exited(Some(1)), Some(RateLimited));
    assert_eq!(exhausted[lifecycle::FAILURE_CLASS], "provider-exhausted");
    assert_eq!(limited[lifecycle::FAILURE_CLASS], "rate-limited");
    assert_eq!(exhausted[lifecycle::EXIT_CODE], "1");
}

/// #16734: a failed step's `loom.sweep` close says why it stopped, and a
/// failed Builder's also says what it left behind and which model ran —
/// all of it past the export allowlist. A success carries none of it.
mod failure_facts {
    use super::*;
    use crate::sweep_registry::step_spawn::failure_facts::{
        self as facts, category, ARTIFACT_BRANCH_PUSHED, ARTIFACT_COMMITS_AHEAD, ARTIFACT_PR_OPEN,
        FAILURE_CATEGORY,
    };

    const ITEM: u32 = 12_340;

    /// A step whose registry entry configured no model or effort: an
    /// OpenCode launch, whose model profile resolves the pair.
    fn insert_unconfigured_step(
        reg: &mut SweepRegistry,
        item: u32,
        role: StepRole,
        pid: u32,
    ) -> String {
        let sweep_id = format!("step-{role}-{item}-1");
        reg.entries.insert(
            sweep_id.clone(),
            SweepInfo {
                model: None,
                effort: None,
                ..SweepInfo::test_fixture(
                    sweep_id.clone(),
                    SweepKind::Step { item, role },
                    pid,
                    reg.compute_step_log_path(item, role),
                )
            },
        );
        sweep_id
    }

    /// Open the step's `loom.sweep` root as the spawn path does, and under it
    /// the `loom.runtime.run` span `worker_spawn` opens for an OpenCode
    /// launch, stamped with the model and effort it resolved.
    fn open_with_opencode_launch(root: &Path, sweep_id: &str, pid: u32) -> Journal {
        let sweep = lifecycle::begin(
            root,
            sweep_id,
            SpanName::Sweep,
            lifecycle::attributes(&[("loom.sweep_id", sweep_id)]),
        )
        .expect("tracing is on");
        lifecycle::child_spawned(root, sweep_id, pid);
        let run = sweep
            .child(
                SpanName::RuntimeRun,
                lifecycle::attributes(&[
                    ("loom.runtime", "opencode"),
                    ("loom.model", "glm-5.4"),
                    ("loom.effort", "high"),
                ]),
            )
            .expect("the run span opens under the root");
        drop(run);
        drop(sweep);
        Journal::for_context(&TraceStore::new(root).path(root, sweep_id))
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A workspace that is a git repo with a default-branch tip, and the
    /// issue's worktree holding a clone whose `feature/issue-N` has `commits`
    /// commits of its own. Returns the default-branch tip.
    fn workspace_with_worktree(root: &Path, commits: usize) -> String {
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let base = git(root, &["rev-parse", "HEAD"]);
        git(root, &["update-ref", "refs/remotes/origin/main", &base]);
        let worktree =
            crate::worktree_root::worktree_root_readable(root).join(format!("issue-{ITEM}"));
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        git(
            root,
            &[
                "clone",
                "-q",
                root.to_str().unwrap(),
                worktree.to_str().unwrap(),
            ],
        );
        let branch = facts::issue_branch(ITEM);
        git(&worktree, &["checkout", "-q", "-b", &branch]);
        for n in 1..=commits {
            git(&worktree, &["commit", "-q", "--allow-empty", "-m", &format!("work {n}")]);
        }
        base
    }

    fn closed(journal: &Journal) -> SpanRecord {
        drained(journal)
            .into_iter()
            .find(|s| s.name == SpanName::Sweep)
            .expect("the step's root span")
    }

    /// The Builder exited 1 with no outcome line, having committed once and
    /// pushed nothing: the close names the missing report, the code, the
    /// work left behind and the model that ran.
    #[test]
    fn a_failed_builder_closes_with_its_category_artifact_and_the_model_that_ran() {
        let dir = tempfile::tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        workspace_with_worktree(dir.path(), 1);
        let pid = dead_pid();
        let id = insert_unconfigured_step(&mut reg, ITEM, StepRole::Builder, pid);
        let journal = open_with_opencode_launch(dir.path(), &id, pid);

        reg.end_step(&id, ITEM, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(1)), None);

        let sweep = closed(&journal);
        assert_eq!(sweep.attributes["loom.result"], "failure");
        assert_eq!(sweep.attributes[lifecycle::FAILURE_CLASS], "exit-1");
        assert_eq!(sweep.attributes[lifecycle::EXIT_CODE], "1");
        assert_eq!(sweep.attributes[FAILURE_CATEGORY], category::NO_REPORT);
        assert_eq!(sweep.attributes["loom.model"], "glm-5.4");
        assert_eq!(sweep.attributes["loom.effort"], "high");
        assert!(!sweep.attributes.contains_key("loom.configured_model"));
        assert_eq!(sweep.attributes[ARTIFACT_COMMITS_AHEAD], "1");
        assert_eq!(sweep.attributes[ARTIFACT_BRANCH_PUSHED], "false");
        assert!(!sweep.attributes.contains_key(ARTIFACT_PR_OPEN), "no forge read, no answer");
        let exported = sweep.clone().bounded();
        for key in facts::KEYS
            .iter()
            .chain(["loom.model", "loom.effort"].iter())
        {
            if sweep.attributes.contains_key(*key) {
                assert!(exported.attributes.contains_key(*key), "export drops {key}");
            }
        }
    }

    /// A pushed branch reads as pushed; the configured model stays beside the
    /// model that ran, and the effort the run resolved replaces the one the
    /// dispatch configured; and a success carries none of the failure facts.
    #[test]
    fn a_pushed_branch_reads_as_pushed_and_a_success_carries_none_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        let base = workspace_with_worktree(dir.path(), 2);
        let worktree =
            crate::worktree_root::worktree_root_readable(dir.path()).join(format!("issue-{ITEM}"));
        let branch = facts::issue_branch(ITEM);
        let tip = git(&worktree, &["rev-parse", "HEAD"]);
        git(&worktree, &["update-ref", &format!("refs/remotes/origin/{branch}"), &tip]);
        let pid = dead_pid();
        let id = insert_step(&mut reg, ITEM, StepRole::Builder, pid);
        reg.entries.get_mut(&id).unwrap().effort = Some("low".into());
        let journal = open_with_opencode_launch(dir.path(), &id, pid);

        reg.end_step(&id, ITEM, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(1)), None);

        let sweep = closed(&journal);
        assert_eq!(sweep.attributes[ARTIFACT_COMMITS_AHEAD], "2");
        assert_eq!(sweep.attributes[ARTIFACT_BRANCH_PUSHED], "true");
        assert_eq!(sweep.attributes["loom.configured_model"], "opus");
        assert_eq!(sweep.attributes["loom.model"], "glm-5.4", "the model that ran");
        assert_eq!(sweep.attributes["loom.effort"], "high", "the effort the run resolved");
        assert_eq!(base.len(), 40);

        // A Judge step's clean exit is a success: no category, no artifact.
        let judge_item = ITEM + 1;
        let judge = insert_step(&mut reg, judge_item, StepRole::Judge, pid);
        let journal = open_sweep_span(dir.path(), &judge, pid);
        reg.end_step(
            &judge,
            judge_item,
            StepRole::Judge,
            Utc::now(),
            StepEnd::Exited(Some(0)),
            None,
        );
        let sweep = closed(&journal);
        assert_eq!(sweep.attributes["loom.result"], "success");
        assert!(!sweep.attributes.contains_key(FAILURE_CATEGORY));
        assert!(!sweep.attributes.contains_key("loom.model"));
        for key in facts::KEYS {
            assert!(!sweep.attributes.contains_key(*key), "{key} on a success");
        }
    }

    /// An exit whose status was not observed has no code; a failed Judge
    /// carries the category and no artifact facts; a failed Builder with no
    /// worktree reports no artifact rather than zero commits.
    #[test]
    fn an_unobserved_exit_has_no_code_and_unknown_work_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        let pid = dead_pid();
        let id = insert_step(&mut reg, ITEM, StepRole::Builder, pid);
        let journal = open_sweep_span(dir.path(), &id, pid);

        reg.end_step(&id, ITEM, StepRole::Builder, Utc::now(), StepEnd::Exited(None), None);

        let sweep = closed(&journal);
        assert_eq!(sweep.attributes[lifecycle::FAILURE_CLASS], "exit-unobserved");
        assert!(!sweep.attributes.contains_key(lifecycle::EXIT_CODE));
        assert_eq!(sweep.attributes[FAILURE_CATEGORY], category::NO_REPORT);
        assert!(!sweep.attributes.contains_key(ARTIFACT_COMMITS_AHEAD), "no worktree read");
        assert!(!sweep.attributes.contains_key(ARTIFACT_BRANCH_PUSHED));
        assert!(!sweep.attributes.contains_key(ARTIFACT_PR_OPEN));

        let judge_item = ITEM + 2;
        let judge = insert_step(&mut reg, judge_item, StepRole::Judge, pid);
        let journal = open_sweep_span(dir.path(), &judge, pid);
        reg.end_step(&judge, judge_item, StepRole::Judge, Utc::now(), StepEnd::TimedOut, None);
        let sweep = closed(&journal);
        assert_eq!(sweep.attributes[lifecycle::FAILURE_CLASS], "timeout-ceiling");
        assert_eq!(sweep.attributes[FAILURE_CATEGORY], category::TIMEOUT);
        for key in [
            ARTIFACT_COMMITS_AHEAD,
            ARTIFACT_BRANCH_PUSHED,
            ARTIFACT_PR_OPEN,
        ] {
            assert!(!sweep.attributes.contains_key(key), "{key} is a Builder fact");
        }
    }

    #[test]
    #[serial_test::serial]
    #[serial_test::serial(loom_config_env)]
    fn closed_branch_pr_is_telemetry_only_when_linking_builder_sessions() {
        use crate::env_test_support::EnvGuard;
        use crate::step_dispatch::{session_ledger, step_end};
        use crate::sweep_registry::{step_spawn::ended, test_support::install_fake_gh};
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _env = EnvGuard::set("LOOM_REPO", "acme/widgets")
            .and_set("LOOM_OPEN_PR_MEMO", Some("1".as_ref()))
            .and_set(session_ledger::ENABLED_ENV, Some("1".as_ref()))
            .and_set("CLAUDE_CONFIG_DIR", Some(root.as_os_str()));
        let (mut reg, _) = fixture_registry(root);
        traced(root);
        reg.config.skip_label_flip = false;
        reg.config.gh_bin = Some(install_fake_gh(root, &root.join("calls"), "412 closed", 0));
        reg.seed_open_pr_memo(ITEM, 537, Utc::now());
        let pid = dead_pid();
        let id = insert_step(&mut reg, ITEM, StepRole::Builder, pid);
        let journal = open_sweep_span(root, &id, pid);
        let session_id = uuid::Uuid::new_v4().to_string();
        let projects = root.join("projects/test");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::write(projects.join(format!("{session_id}.jsonl")), "{}").unwrap();
        session_ledger::note_session(
            root,
            &id,
            session_ledger::NotedSession {
                session_id,
                resumed: false,
            },
        );
        ended::note_post(
            root,
            &id,
            Some(SweepRegistry::step_post_state(StepRole::Builder, &[], false, true, false)),
        );
        reg.end_step(&id, ITEM, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(0)), None);
        assert_eq!(closed(&journal).attributes["loom.pr_number"], "412");
        step_end::settle(root, &Arc::new(Mutex::new(reg)));
        assert!(matches!(
            session_ledger::decide_for(root, 537, StepRole::Doctor),
            session_ledger::Decision::Resume(_)
        ));
        assert!(!session_ledger::load(root)
            .records
            .iter()
            .any(|r| r.item == 412));
    }

    /// The forge read answers "open PR", "no PR", and — when it fails —
    /// nothing, which never reads as a closed or absent PR.
    #[test]
    fn the_pr_read_distinguishes_open_none_and_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        traced(dir.path());
        let fake_gh = |answer: &str| {
            let path = dir.path().join("fake-gh.sh");
            std::fs::write(&path, format!("#!/usr/bin/env bash\n{answer}\n")).unwrap();
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
            path
        };
        let (mut reg, _) = fixture_registry(dir.path());
        reg.config.skip_label_flip = false;
        let seen = dir.path().join("gh-args.txt");

        reg.config.gh_bin = Some(fake_gh(&format!(
            "printf '%s\\n' \"$*\" > '{}'\nprintf '412 open\\n'",
            seen.display()
        )));
        assert_eq!(
            reg.builder_pr_state(ITEM),
            Some(facts::PrRead::Pr {
                number: 412,
                open: true
            })
        );
        let args = std::fs::read_to_string(&seen).unwrap();
        assert!(args.contains(&format!("feature/issue-{ITEM}")), "{args}");
        assert!(args.contains("state=all"), "{args}");

        reg.config.gh_bin = Some(fake_gh("printf 'none\\n'"));
        assert_eq!(reg.builder_pr_state(ITEM), Some(facts::PrRead::None));

        reg.config.gh_bin = Some(fake_gh("exit 1"));
        assert_eq!(reg.builder_pr_state(ITEM), None, "a failed read is no answer");

        reg.config.gh_bin = Some(fake_gh("printf ''"));
        assert_eq!(reg.builder_pr_state(ITEM), None, "an unreadable answer is no answer");

        reg.config.gh_bin = Some(fake_gh("printf '412 closed\\n'"));
        assert_eq!(
            reg.builder_pr_state(ITEM),
            Some(facts::PrRead::Pr {
                number: 412,
                open: false
            })
        );

        // End-to-end pushed branch + open PR on a failed Builder close:
        workspace_with_worktree(dir.path(), 2);
        let worktree =
            crate::worktree_root::worktree_root_readable(dir.path()).join(format!("issue-{ITEM}"));
        let branch = facts::issue_branch(ITEM);
        let tip = git(&worktree, &["rev-parse", "HEAD"]);
        git(&worktree, &["update-ref", &format!("refs/remotes/origin/{branch}"), &tip]);
        let pr_read = Some(facts::PrRead::Pr {
            number: 412,
            open: true,
        });
        let attrs = reg
            .failure_close_attributes(
                facts::FailureCloseInputs {
                    sweep_id: "step-builder-open-pr-1",
                    role: StepRole::Builder,
                    item: ITEM,
                    log_path: &dir.path().join("absent.log"),
                    section: None,
                    window: (Utc::now(), Utc::now()),
                    step_runtime: Some("opencode"),
                },
                None,
                pr_read,
                None,
            )
            .0;
        assert_eq!(attrs[ARTIFACT_COMMITS_AHEAD], "2");
        assert_eq!(attrs[ARTIFACT_BRANCH_PUSHED], "true");
        assert_eq!(attrs[ARTIFACT_PR_OPEN], "true");

        // Unavailable forge read (`pr_read = None`) omits `pr_open`, while an
        // established `PrRead::None` reports `"false"` and 0 commits ahead
        // reports `"0"`.
        let unavailable = reg
            .failure_close_attributes(
                facts::FailureCloseInputs {
                    sweep_id: "step-builder-unavail-1",
                    role: StepRole::Builder,
                    item: ITEM,
                    log_path: &dir.path().join("absent.log"),
                    section: None,
                    window: (Utc::now(), Utc::now()),
                    step_runtime: Some("opencode"),
                },
                None,
                None,
                None,
            )
            .0;
        assert!(!unavailable.contains_key(ARTIFACT_PR_OPEN));
        let established_none = reg
            .failure_close_attributes(
                facts::FailureCloseInputs {
                    sweep_id: "step-builder-nopr-1",
                    role: StepRole::Builder,
                    item: ITEM,
                    log_path: &dir.path().join("absent.log"),
                    section: None,
                    window: (Utc::now(), Utc::now()),
                    step_runtime: Some("opencode"),
                },
                None,
                Some(facts::PrRead::None),
                None,
            )
            .0;
        assert_eq!(established_none[ARTIFACT_PR_OPEN], "false");
    }

    #[test]
    fn launch_model_and_effort_resolve_across_runtimes_and_log_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        let pid = dead_pid();

        // Claude, Codex and OpenCode via `loom.runtime.run`, plus an OpenCode
        // / tier-3 launch whose `# LOOM_LAUNCH` line in the step log is the
        // only record (run span omitted).
        for (idx, runtime, run_pair, log_launch, want_model, want_effort) in [
            (
                10_u32,
                "claude",
                Some(("claude-opus-4-6", "high")),
                None,
                "claude-opus-4-6",
                "high",
            ),
            (11_u32, "codex", Some(("gpt-5-codex", "medium")), None, "gpt-5-codex", "medium"),
            (12_u32, "opencode", Some(("glm-5.4", "high")), None, "glm-5.4", "high"),
            (
                13_u32,
                "opencode",
                None,
                Some(
                    r#"# LOOM_LAUNCH {"schema":1,"runtime":"opencode","model":"gemini-2.5-pro","effort":"medium"}"#,
                ),
                "gemini-2.5-pro",
                "medium",
            ),
        ] {
            let item = ITEM + idx;
            let id = insert_unconfigured_step(&mut reg, item, StepRole::Builder, pid);
            reg.entries.get_mut(&id).unwrap().runtime = runtime.into();
            let sweep = lifecycle::begin(
                dir.path(),
                &id,
                SpanName::Sweep,
                lifecycle::attributes(&[("loom.sweep_id", &id)]),
            )
            .unwrap();
            if let Some((m, e)) = run_pair {
                let run = sweep
                    .child(
                        SpanName::RuntimeRun,
                        lifecycle::attributes(&[
                            ("loom.runtime", runtime),
                            ("loom.model", m),
                            ("loom.effort", e),
                        ]),
                    )
                    .unwrap();
                drop(run);
            }
            drop(sweep);
            if let Some(launch_line) = log_launch {
                let log = reg.compute_step_log_path(item, StepRole::Builder);
                std::fs::create_dir_all(log.parent().unwrap()).unwrap();
                std::fs::write(
                    &log,
                    format!(
                        "==== loom-daemon dispatch: t sweep_id={id} item={item} step=builder ====\n\
                         {launch_line}\n"
                    ),
                )
                .unwrap();
            }
            let journal = Journal::for_context(&TraceStore::new(dir.path()).path(dir.path(), &id));
            reg.end_step(&id, item, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(1)), None);
            let closed_span = closed(&journal);
            assert_eq!(closed_span.attributes["loom.model"], want_model, "case {idx}");
            assert_eq!(closed_span.attributes["loom.effort"], want_effort, "case {idx}");
        }
    }

    #[test]
    #[serial_test::serial(opencode_db_env)]
    fn a_failed_builder_carries_tokens_and_cost_distinguishes_missing_or_unpriced_from_zero_and_keeps_per_model_spans(
    ) {
        use crate::sweep_registry::step_spawn::capture::{emit_step_capture, StepCapture};

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, model TEXT, tokens_input INTEGER,
             tokens_output INTEGER, tokens_reasoning INTEGER, tokens_cache_read INTEGER,
             tokens_cache_write INTEGER, directory TEXT NOT NULL, time_created INTEGER NOT NULL);
             INSERT INTO session VALUES (
               'ses_glm', '{\"id\":\"glm-5.4\",\"providerID\":\"zai-coding-plan\"}',
               1000, 200, 0, 300, 50, '/ws', 1
             );
             INSERT INTO session VALUES (
               'ses_opus', '{\"id\":\"claude-opus-4-6\",\"providerID\":\"anthropic\"}',
               2000, 400, 0, 0, 0, '/ws', 2
             );
             INSERT INTO session VALUES (
               'ses_haiku', '{\"id\":\"claude-haiku-4-5\",\"providerID\":\"anthropic\"}',
               1000, 100, 0, 0, 0, '/ws', 3
             );
             INSERT INTO session VALUES (
               'ses_unpriced', '{\"id\":\"an-unpriced-fixture-model\",\"providerID\":\"fixture\"}',
               80, 20, 0, 0, 0, '/ws', 4
             );",
        )
        .unwrap();
        drop(conn);
        std::env::set_var(crate::opencode_usage::OPENCODE_DB_ENV, &db);

        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        let pid = dead_pid();

        // 1. OpenCode GLM-5.4 has both USD rates and plan-credit weights.
        //    The close carries both estimates alongside the per-model usage span.
        let item_glm = ITEM + 20;
        let id_glm = insert_unconfigured_step(&mut reg, item_glm, StepRole::Builder, pid);
        reg.entries.get_mut(&id_glm).unwrap().runtime = "opencode".into();
        let log_glm = reg.compute_step_log_path(item_glm, StepRole::Builder);
        std::fs::create_dir_all(log_glm.parent().unwrap()).unwrap();
        std::fs::write(
            &log_glm,
            format!(
                "==== loom-daemon dispatch: t sweep_id={id_glm} item={item_glm} step=builder ====\n\
                 # LOOM_RUNTIME_RESOLVED runtime=opencode\n\
                 # LOOM_LAUNCH {{\"schema\":1,\"runtime\":\"opencode\",\"provider\":\"zai-coding-plan\",\"model\":\"glm-5.4\",\"effort\":\"high\"}}\n\
                 {{\"type\":\"step_finish\",\"sessionID\":\"ses_glm\"}}\n"
            ),
        )
        .unwrap();
        let journal_glm = open_with_opencode_launch(dir.path(), &id_glm, pid);
        let started = Utc::now() - chrono::Duration::minutes(5);
        reg.end_step(&id_glm, item_glm, StepRole::Builder, started, StepEnd::Exited(Some(1)), None);
        let completed_glm = journal_glm.completed().unwrap();
        let sweep_glm = completed_glm
            .iter()
            .find(|s| s.name == SpanName::Sweep)
            .unwrap()
            .clone();
        assert_eq!(sweep_glm.attributes["loom.tokens.input"], "1000");
        assert_eq!(sweep_glm.attributes["loom.tokens.output"], "200");
        assert_eq!(sweep_glm.attributes["loom.tokens.cache_read"], "300");
        assert_eq!(sweep_glm.attributes["loom.tokens.cache_write"], "50");
        assert_eq!(sweep_glm.attributes["loom.tokens.total"], "1550");
        assert_ne!(sweep_glm.attributes["loom.pricing.source"], "unpriced");
        assert!(
            sweep_glm.attributes["loom.cost.usd_estimate"]
                .parse::<f64>()
                .unwrap()
                > 0.0
        );
        assert!(sweep_glm
            .attributes
            .contains_key("loom.cost.plan_credits_estimate"));
        assert!(!sweep_glm
            .attributes
            .contains_key("loom.usage.missing_reason"));

        emit_step_capture(&StepCapture {
            root: dir.path().to_path_buf(),
            role: StepRole::Builder,
            item: item_glm,
            sweep_id: id_glm.clone(),
            trace_context: Some(sweep_glm.context.clone()),
            started_at: started,
            outcome: RoleTickOutcome::Failure("exit 1".into()),
            step_outcome: None,
            failure: None,
            model: String::new(),
            effort: String::new(),
            stage: "builder".into(),
            log_path: log_glm,
            runtime: Some("opencode".into()),
            usage: None,
        });
        let usage_glm: Vec<_> = journal_glm
            .completed()
            .unwrap()
            .into_iter()
            .filter(|s| s.name == SpanName::RuntimeUsage)
            .collect();
        assert_eq!(usage_glm.len(), 1, "per-model usage span preserved");
        assert_eq!(usage_glm[0].attributes["loom.model"], "glm-5.4");

        // 2. Two priced models in one attempt (`ses_opus` + `ses_haiku`): the
        //    failure close sums tokens and USD across both, while
        //    `emit_step_capture` keeps one `loom.runtime.usage` span per model.
        let item_priced = ITEM + 21;
        let id_priced = insert_unconfigured_step(&mut reg, item_priced, StepRole::Builder, pid);
        reg.entries.get_mut(&id_priced).unwrap().runtime = "opencode".into();
        let log_priced = reg.compute_step_log_path(item_priced, StepRole::Builder);
        std::fs::write(
            &log_priced,
            format!(
                "==== loom-daemon dispatch: t sweep_id={id_priced} item={item_priced} step=builder ====\n\
                 # LOOM_RUNTIME_RESOLVED runtime=opencode\n\
                 # LOOM_LAUNCH {{\"schema\":1,\"runtime\":\"opencode\",\"provider\":\"anthropic\",\"model\":\"claude-opus-4-6\",\"effort\":\"high\"}}\n\
                 {{\"type\":\"step_finish\",\"sessionID\":\"ses_opus\"}}\n\
                 {{\"type\":\"step_finish\",\"sessionID\":\"ses_haiku\"}}\n"
            ),
        )
        .unwrap();
        let journal_priced = open_sweep_span(dir.path(), &id_priced, pid);
        reg.end_step(
            &id_priced,
            item_priced,
            StepRole::Builder,
            started,
            StepEnd::Exited(Some(1)),
            None,
        );
        let sweep_priced = journal_priced
            .completed()
            .unwrap()
            .into_iter()
            .find(|s| s.name == SpanName::Sweep)
            .unwrap();
        assert_eq!(sweep_priced.attributes["loom.tokens.input"], "3000");
        assert_eq!(sweep_priced.attributes["loom.tokens.output"], "500");
        assert_eq!(sweep_priced.attributes["loom.tokens.total"], "3500");
        let usd: f64 = sweep_priced.attributes["loom.cost.usd_estimate"]
            .parse()
            .unwrap();
        assert!(usd > 0.0, "priced models produce a positive USD estimate: {usd}");
        assert_ne!(sweep_priced.attributes["loom.pricing.source"], "unpriced");
        emit_step_capture(&StepCapture {
            root: dir.path().to_path_buf(),
            role: StepRole::Builder,
            item: item_priced,
            sweep_id: id_priced.clone(),
            trace_context: Some(sweep_priced.context.clone()),
            started_at: started,
            outcome: RoleTickOutcome::Failure("exit 1".into()),
            step_outcome: None,
            failure: None,
            model: String::new(),
            effort: String::new(),
            stage: "builder".into(),
            log_path: log_priced,
            runtime: Some("opencode".into()),
            usage: None,
        });
        let per_model: Vec<_> = journal_priced
            .completed()
            .unwrap()
            .into_iter()
            .filter(|s| s.name == SpanName::RuntimeUsage)
            .collect();
        assert_eq!(per_model.len(), 2, "both per-model usage spans preserved");

        // A model without a rate still reports its measured usage on the close.
        let item_unpriced = ITEM + 23;
        let id_unpriced = insert_unconfigured_step(&mut reg, item_unpriced, StepRole::Builder, pid);
        reg.entries.get_mut(&id_unpriced).unwrap().runtime = "opencode".into();
        std::fs::write(
            reg.compute_step_log_path(item_unpriced, StepRole::Builder),
            format!(
                "==== loom-daemon dispatch: t sweep_id={id_unpriced} item={item_unpriced} step=builder ====\n\
                 # LOOM_RUNTIME_RESOLVED runtime=opencode\n\
                 {{\"type\":\"step_finish\",\"sessionID\":\"ses_unpriced\"}}\n"
            ),
        )
        .unwrap();
        let journal_unpriced = open_sweep_span(dir.path(), &id_unpriced, pid);
        reg.end_step(
            &id_unpriced,
            item_unpriced,
            StepRole::Builder,
            started,
            StepEnd::Exited(Some(1)),
            None,
        );
        let unpriced = closed(&journal_unpriced);
        assert_eq!(unpriced.attributes["loom.tokens.total"], "100");
        assert_eq!(unpriced.attributes["loom.pricing.source"], "unpriced");
        assert!(!unpriced.attributes.contains_key("loom.cost.usd_estimate"));

        // 3. Missing usage (`no_session_id`): no token or cost attributes on
        //    the close, and `loom.usage.missing_reason` names why — distinct
        //    from a measured zero (`usage_close_attributes(&[zero_row])`).
        let item_missing = ITEM + 22;
        let id_missing = insert_unconfigured_step(&mut reg, item_missing, StepRole::Builder, pid);
        reg.entries.get_mut(&id_missing).unwrap().runtime = "opencode".into();
        let log_missing = reg.compute_step_log_path(item_missing, StepRole::Builder);
        std::fs::write(
            &log_missing,
            format!(
                "==== loom-daemon dispatch: t sweep_id={id_missing} item={item_missing} step=builder ====\n\
                 # LOOM_RUNTIME_RESOLVED runtime=opencode\n\
                 # LOOM_LAUNCH {{\"schema\":1,\"runtime\":\"opencode\",\"provider\":\"zai-coding-plan\",\"model\":\"glm-5.4\"}}\n"
            ),
        )
        .unwrap();
        let journal_missing = open_sweep_span(dir.path(), &id_missing, pid);
        reg.end_step(
            &id_missing,
            item_missing,
            StepRole::Builder,
            started,
            StepEnd::Exited(Some(1)),
            None,
        );
        std::env::remove_var(crate::opencode_usage::OPENCODE_DB_ENV);

        let sweep_missing = closed(&journal_missing);
        assert_eq!(sweep_missing.attributes["loom.usage.missing_reason"], "no_session_id");
        assert!(!sweep_missing.attributes.contains_key("loom.tokens.total"));
        assert!(!sweep_missing
            .attributes
            .contains_key("loom.cost.usd_estimate"));

        // 4. The capture reuses the close's read (#16771): with the store gone
        //    and no session id in the section, only the handed-over rows can
        //    produce this usage span.
        let reused = crate::role_tick_telemetry::StepUsageRead {
            runtime_name: Some("opencode".into()),
            rows: Some(vec![crate::script_helpers::sweep_experiment::ModelUsageTotals {
                model: "reused-fixture-model".into(),
                input: 7,
                output: 3,
                ..Default::default()
            }]),
            missing_reason: None,
        };
        emit_step_capture(&StepCapture {
            root: dir.path().to_path_buf(),
            role: StepRole::Builder,
            item: item_missing,
            sweep_id: id_missing.clone(),
            trace_context: Some(sweep_missing.context.clone()),
            started_at: started,
            outcome: RoleTickOutcome::Failure("exit 1".into()),
            step_outcome: None,
            failure: None,
            model: String::new(),
            effort: String::new(),
            stage: "builder".into(),
            log_path: log_missing,
            runtime: Some("opencode".into()),
            usage: Some(reused),
        });
        let reused_spans: Vec<_> = journal_missing
            .completed()
            .unwrap()
            .into_iter()
            .filter(|s| s.name == SpanName::RuntimeUsage)
            .collect();
        assert_eq!(reused_spans.len(), 1, "{reused_spans:?}");
        assert_eq!(reused_spans[0].attributes["loom.model"], "reused-fixture-model");
    }

    #[test]
    fn a_failed_step_emits_bounded_scrubbed_stderr_log_tied_to_the_sweep_span_and_roll_stop_is_not_a_failure(
    ) {
        use crate::observability::otlp::build_logs_request;
        use crate::telemetry::kinds::step_stderr::{
            MAX_STDERR_TAIL_BYTES, REDACTION_KEY, STEP_STDERR_LOG_ATTRIBUTE_KEYS,
        };
        use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};
        use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;

        let dir = tempfile::tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        let pid = dead_pid();
        let item = ITEM + 30;
        let id = insert_unconfigured_step(&mut reg, item, StepRole::Builder, pid);
        reg.entries.get_mut(&id).unwrap().runtime = "opencode".into();
        let log = reg.compute_step_log_path(item, StepRole::Builder);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let gh_tok = concat!("ghp", "_LOOMFIXTUREAAAAAAAAAAAAAAAAAAAAAAAA");
        let filler = "stderr: retrying request after upstream 503\n".repeat(60);
        std::fs::write(
            &log,
            format!(
                "==== loom-daemon dispatch: t sweep_id={id} item={item} step=builder ====\n\
                 # LOOM_RUNTIME_RESOLVED runtime=opencode\n\
                 {{\"type\":\"tool_use\",\"part\":{{\"output\":\"DO_NOT_LEAK_TOOL_OUTPUT\"}}}}\n\
                 {filler}\
                 fatal: provider rejected {gh_tok}\n"
            ),
        )
        .unwrap();
        let journal = open_with_opencode_launch(dir.path(), &id, pid);
        let (_, captured) = crate::observability::ops::capture::capture(|| {
            reg.end_step(&id, item, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(1)), None);
        });
        let sweep = closed(&journal);
        let (record, ctx) = captured
            .records_with_context
            .iter()
            .find(|(r, _)| matches!(r, TelemetryRecord::StepStderr(_)))
            .expect("failed step emits step.stderr")
            .clone();
        assert_eq!(ctx.as_ref(), Some(&sweep.context));

        let mut env = TelemetryEnvelope::new("host-1", record);
        env.trace_context = ctx;
        let batch = build_logs_request(&[env]).expect("logs request");
        let otlp = &batch.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(otlp.trace_id, sweep.context.trace_id.bytes());
        assert_eq!(otlp.span_id, sweep.context.span_id.bytes());
        let Some(Any::StringValue(body)) = otlp.body.as_ref().and_then(|b| b.value.as_ref()) else {
            panic!("step.stderr body must be a string: {:?}", otlp.body);
        };
        assert!(body.len() <= MAX_STDERR_TAIL_BYTES, "len={}", body.len());
        assert!(body.contains("fatal: provider rejected [REDACTED:github-token]"), "{body}");
        assert!(!body.contains(gh_tok));
        assert!(!body.contains("DO_NOT_LEAK_TOOL_OUTPUT"));

        // Collector survival: every attribute key on the OTLP log record is in
        // `context: log`'s `keep_keys`, and `transform/step_stderr_redaction`
        // runs in the logs pipeline ahead of `transform/privacy`.
        let gateway = include_str!("../../../../defaults/observability/collector/config.yaml");
        let log_keep = gateway
            .split("transform/privacy:\n")
            .nth(1)
            .unwrap()
            .split("context: log\n")
            .nth(1)
            .unwrap()
            .lines()
            .find(|line| line.contains("keep_keys(attributes"))
            .unwrap();
        for key in STEP_STDERR_LOG_ATTRIBUTE_KEYS {
            assert!(
                log_keep.contains(&format!("\"{key}\"")),
                "collector log keep_keys drops {key}"
            );
        }
        assert!(otlp.attributes.iter().any(|kv| kv.key == REDACTION_KEY));
        assert!(gateway.contains("transform/step_stderr_redaction, transform/privacy"));

        // Review fixture (#16771): with no saved span context the record has
        // nothing to join, so none is emitted.
        let section = std::fs::read_to_string(&log).unwrap();
        let (_, unjoined) = crate::observability::ops::capture::capture(|| {
            reg.emit_step_stderr(
                &id,
                StepRole::Builder,
                item,
                None,
                Some(&section),
                &sweep.attributes,
                None,
            );
        });
        assert!(
            !unjoined
                .records
                .iter()
                .chain(unjoined.records_with_context.iter().map(|(r, _)| r))
                .any(|r| matches!(r, TelemetryRecord::StepStderr(_))),
            "no step.stderr without the failing span's context"
        );
        let (_, joined) = crate::observability::ops::capture::capture(|| {
            reg.emit_step_stderr(
                &id,
                StepRole::Builder,
                item,
                None,
                Some(&section),
                &sweep.attributes,
                Some(sweep.context.clone()),
            );
        });
        assert!(joined
            .records_with_context
            .iter()
            .any(|(r, c)| matches!(r, TelemetryRecord::StepStderr(_)) && c.is_some()));

        // #17686: a failed Claude step whose only diagnostic is its wrapper's.
        let claude_item = ITEM + 32;
        let claude_id = insert_unconfigured_step(&mut reg, claude_item, StepRole::Judge, pid);
        reg.entries.get_mut(&claude_id).unwrap().runtime = "claude".into();
        let claude_log = reg.compute_step_log_path(claude_item, StepRole::Judge);
        std::fs::create_dir_all(claude_log.parent().unwrap()).unwrap();
        let named = "[2026-12-22T19:18:17Z] [ERROR] Non-transient error detected - not retrying";
        std::fs::write(
            &claude_log,
            format!(
                "==== loom-daemon dispatch: t sweep_id={claude_id} item={claude_item} step=judge ====\n\
                 # LOOM_CLI_START runtime=claude\n\
                 [2026-12-22T19:18:15Z] [INFO] Attempt 1/5: Starting Claude CLI\n\
                 {named}\n"
            ),
        )
        .unwrap();
        let _claude_span = open_sweep_span(dir.path(), &claude_id, pid);
        let (_, claude_captured) = crate::observability::ops::capture::capture(|| {
            reg.end_step(
                &claude_id,
                claude_item,
                StepRole::Judge,
                Utc::now(),
                StepEnd::Exited(Some(1)),
                None,
            );
        });
        let texts: Vec<_> = claude_captured
            .records_with_context
            .iter()
            .filter_map(|(r, _)| match r {
                TelemetryRecord::StepStderr(r) => Some(r.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, [named]);

        // Roll interruption: not a failure, so no failure_category and no step.stderr.
        let roll_item = ITEM + 31;
        let roll_id = insert_unconfigured_step(&mut reg, roll_item, StepRole::Builder, pid);
        let roll_journal = open_with_opencode_launch(dir.path(), &roll_id, pid);
        note_stopped(Some(pid), "roll-item", RollDisposition::Paused);
        let (_, roll_captured) = crate::observability::ops::capture::capture(|| {
            reg.end_step(
                &roll_id,
                roll_item,
                StepRole::Builder,
                Utc::now(),
                StepEnd::Cancelled,
                None,
            );
        });
        let roll_sweep = closed(&roll_journal);
        assert_eq!(roll_sweep.attributes["loom.result"], "interrupted_by_roll");
        assert!(!roll_sweep.attributes.contains_key(FAILURE_CATEGORY));
        assert!(!roll_sweep.attributes.contains_key(lifecycle::FAILURE_CLASS));
        assert!(
            !roll_captured
                .records
                .iter()
                .any(|r| matches!(r, TelemetryRecord::StepStderr(_))),
            "a planned roll stop must not emit step.stderr"
        );
    }
}

/// #14234: a close with a line and a noted post-state records whether the
/// forge agreed with the class the step claimed.
mod agrees {
    use super::*;
    use crate::step_dispatch::outcome_ledger::PostState;

    const KEY: &str = "loom.step.outcome.agrees";
    const MOVED: PostState = PostState {
        moved: true,
        closed: false,
        claim_held: false,
        noop_marker: false,
    };
    const UNMOVED: PostState = PostState {
        moved: false,
        closed: false,
        claim_held: false,
        noop_marker: false,
    };

    fn close(
        line: Option<&StepOutcomeLine>,
        post: Option<PostState>,
        refused: Option<ProviderRefusal>,
    ) -> TraceAttributes {
        let end = StepEnd::Exited(Some(0));
        let outcome = super::super::super::capture::tick_outcome(StepRole::Judge, end, line);
        sweep_close(
            end,
            line,
            &outcome,
            StepRole::Judge,
            None,
            None,
            None,
            None,
            None,
            false,
            refused,
            post,
            None,
            None,
            None,
        )
        .1
    }

    #[test]
    fn a_verdict_the_forge_shows_agrees() {
        let c = close(Some(&line(StepOutcomeClass::Verdict)), Some(MOVED), None);
        assert_eq!(c[KEY], "true");
    }

    /// The step claimed `verdict`, the item did not move: the ledger says
    /// `failed`, the claim is recorded as a disagreement, and nothing else
    /// on the close changes.
    #[test]
    fn a_verdict_the_forge_does_not_show_disagrees() {
        let verdict = line(StepOutcomeClass::Verdict);
        let c = close(Some(&verdict), Some(UNMOVED), None);
        assert_eq!(c[KEY], "false");
        assert_eq!(c["loom.step.outcome.class"], "verdict");
        let mut without = close(Some(&verdict), None, None);
        let mut with = c;
        with.remove(KEY);
        without.remove(KEY);
        assert_eq!(with, without, "the attribute is the only difference");
    }

    #[test]
    fn a_noop_on_an_unmoved_item_agrees() {
        let c = close(Some(&line(StepOutcomeClass::Noop)), Some(UNMOVED), None);
        assert_eq!(c[KEY], "true");
    }

    #[test]
    fn a_held_claim_disagrees_with_anything_but_failed() {
        let held = PostState {
            claim_held: true,
            ..UNMOVED
        };
        assert_eq!(close(Some(&line(StepOutcomeClass::Verdict)), Some(held), None)[KEY], "false");
        assert_eq!(close(Some(&line(StepOutcomeClass::Failed)), Some(held), None)[KEY], "true");
    }

    #[test]
    fn absent_without_a_line_without_a_post_state_or_on_a_provider_refusal() {
        assert!(!close(None, Some(MOVED), None).contains_key(KEY), "no line");
        let verdict = line(StepOutcomeClass::Verdict);
        assert!(!close(Some(&verdict), None, None).contains_key(KEY), "no post-state");
        // #13966 / #16599: the ledger records the refusal whatever the forge
        // shows, so there is no class of the step's to compare.
        for refusal in [ProviderRefusal::Exhausted, ProviderRefusal::RateLimited] {
            assert!(
                !close(Some(&verdict), Some(MOVED), Some(refusal)).contains_key(KEY),
                "{refusal:?}"
            );
        }
    }

    /// The close reads the noted post-state without consuming it: the tick's
    /// `take_post` still gets it.
    #[test]
    fn peeking_the_post_state_leaves_it_for_the_tick() {
        use super::super::super::ended::{note_post, peek_post, take_post};
        let root = std::path::Path::new("/tmp/peek-post-14234");
        note_post(root, "step-judge-1-1", Some(MOVED));
        assert_eq!(peek_post(root, "step-judge-1-1"), Some(Some(MOVED)));
        assert_eq!(peek_post(root, "step-judge-1-1"), Some(Some(MOVED)), "peek twice");
        assert_eq!(take_post(root, "step-judge-1-1"), Some(Some(MOVED)));
        assert_eq!(peek_post(root, "step-judge-1-1"), None);
    }
}

/// #14898: the Judge verdict of record rides the step's `loom.sweep` close,
/// beside the raw line class — including when a posted verdict survived a
/// missing line. The fixture registry has no `gh` on the step's PATH, so a
/// close that passes this suite made no forge request under the registry
/// lock.
mod verdict {
    use super::*;
    use crate::observability::pick_journal::{self, JournalEntry};
    use crate::observability::step_verdict::{judge_verdict_of_record, Projection};
    use chrono::TimeZone;
    use serial_test::serial;
    use std::path::PathBuf;

    const VERDICT: &str = "loom.step.outcome.verdict";
    const REASON_SET: &str = "loom.step.outcome.reason_set";
    const HEAD: &str = "loom.step.outcome.head_sha";

    fn projection(reason: &str, set: &'static str, head: Option<&str>) -> Projection {
        Projection {
            class: "verdict",
            reason: reason.to_string(),
            reason_set: set,
            head_sha: head.map(str::to_string),
            ..Projection::default()
        }
    }

    fn close_attrs(verdict: Option<&Projection>) -> TraceAttributes {
        let line = StepOutcomeLine {
            role: "judge".into(),
            target: 31,
            class: StepOutcomeClass::Verdict,
            reason: "r".into(),
        };
        sweep_close(
            StepEnd::Exited(Some(0)),
            Some(&line),
            &RoleTickOutcome::Success,
            StepRole::Judge,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            verdict,
            None,
            None,
        )
        .1
    }

    #[test]
    fn a_verdict_projection_rides_the_close_beside_the_raw_class() {
        let p = projection("approved", "judge_v1", Some("aaa111"));
        let c = close_attrs(Some(&p));
        assert_eq!(c[VERDICT], "approved");
        assert_eq!(c[REASON_SET], "judge_v1");
        assert_eq!(c[HEAD], "aaa111");
        assert_eq!(c["loom.step.outcome.class"], "verdict", "the raw class stays");
        // A headless verdict carries no head attribute, never a fabricated one.
        let p = projection("reviewed", "judge_step_v2", None);
        let c = close_attrs(Some(&p));
        assert_eq!(c[VERDICT], "reviewed");
        assert_eq!(c[REASON_SET], "judge_step_v2");
        assert!(!c.contains_key(HEAD));
    }

    #[test]
    fn effective_class_recovers_verdict_when_outcome_line_was_omitted() {
        let p = projection("approved", "judge_v1", Some("bbb222"));
        let outcome = crate::sweep_registry::step_spawn::capture::tick_outcome(
            StepRole::Judge,
            StepEnd::Exited(Some(0)),
            None,
        );
        let (_, c) = sweep_close(
            StepEnd::Exited(Some(0)),
            None,
            &outcome,
            StepRole::Judge,
            Some("claude"),
            Some("claude-opus-5"),
            None,
            None,
            Some(99),
            false,
            None,
            None,
            Some(&p),
            None,
            None,
        );
        assert_eq!(c["loom.step.outcome.class"], "none", "raw line class stays none");
        assert_eq!(c["loom.step.outcome.effective_class"], "verdict");
        assert_eq!(c["loom.lane"], "step");
    }

    #[test]
    fn without_a_projection_no_verdict_attribute_is_fabricated() {
        let c = close_attrs(None);
        for key in [VERDICT, REASON_SET, HEAD] {
            assert!(!c.contains_key(key), "{key} without a verdict");
        }
    }

    /// The step's journal file, in a private dir of this test's own.
    fn journal_file(root: &Path, sweep_id: &str, entries: &[JournalEntry]) -> PathBuf {
        let dir = tempfile::tempdir().unwrap();
        std::env::remove_var(pick_journal::PICK_JOURNAL_DIR_ENV);
        std::env::set_var(pick_journal::PICK_JOURNAL_DIR_ENV, dir.path());
        let path = pick_journal::step_path(root, sweep_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = entries
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, format!("{body}\n")).unwrap();
        // Keep the dir alive past the return: the journal must survive the
        // close for the drain to take.
        std::mem::forget(dir);
        path
    }

    fn at(minute: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 21, 3, minute, 0).unwrap()
    }

    /// One ended judge step with `entries` in its journal and `lines` in its
    /// log's own dispatch section: the drained close of its `loom.sweep`.
    fn closed_step(item: u32, entries: &[JournalEntry], lines: &str) -> SpanRecord {
        let dir = tempfile::tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        let pid = dead_pid();
        let id = insert_step(&mut reg, item, StepRole::Judge, pid);
        reg.entries.get_mut(&id).unwrap().runtime = "claude".into();
        let journal = journal_file(dir.path(), &id, entries);
        let log = reg.compute_step_log_path(item, StepRole::Judge);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!(
                "==== loom-daemon dispatch: t sweep_id={id} item={item} step=judge ====\n{lines}"
            ),
        )
        .unwrap();
        let span = open_sweep_span(dir.path(), &id, pid);

        reg.end_step(&id, item, StepRole::Judge, Utc::now(), StepEnd::Exited(Some(0)), None);

        assert!(journal.is_file(), "the close peeked the journal, it never took it");
        std::env::remove_var(pick_journal::PICK_JOURNAL_DIR_ENV);
        drop(span);
        // The closed root is drained from the store, not the live journal.
        let journal = Journal::for_context(&TraceStore::new(dir.path()).path(dir.path(), &id));
        drained(&journal)
            .into_iter()
            .find(|s| s.name == SpanName::Sweep)
            .unwrap()
    }

    fn verdict_write(minute: u32, item: u32, action: &str, sha: &str) -> JournalEntry {
        JournalEntry::Applied {
            at: at(minute),
            number: item,
            is_pr: true,
            action: action.to_string(),
            by: "verdict-labels".to_string(),
            head_sha: Some(sha.to_string()),
        }
    }

    fn reviewed(minute: u32, item: u32, sha: &str) -> JournalEntry {
        JournalEntry::Reviewed {
            at: at(minute),
            number: item,
            head_sha: sha.to_string(),
        }
    }

    const LINE: &str = "LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x\n";

    #[test]
    #[serial]
    fn an_approval_and_a_changes_request_close_with_their_written_verdicts() {
        for (action, sha) in [("approved", "aaa111"), ("changes_requested", "bbb222")] {
            let sweep = closed_step(31, &[verdict_write(1, 31, action, sha)], LINE);
            assert_eq!(sweep.attributes[VERDICT], action, "{action}");
            assert_eq!(sweep.attributes[REASON_SET], "judge_v1", "{action}");
            assert_eq!(sweep.attributes[HEAD], sha, "{action}");
            assert_eq!(sweep.attributes["loom.step.outcome.class"], "verdict");
            assert!(!sweep
                .attributes
                .contains_key("loom.step.missing_outcome.reason"));
        }
    }

    /// The line-only fallback names `reviewed` under `judge_step_v2` with the
    /// head captured at the evaluation — a PR that advanced between the
    /// evaluation and the capture cannot change it (the close reads no PR
    /// tip; the journaled head is the only one it can name).
    #[test]
    #[serial]
    fn a_line_only_verdict_closes_reviewed_with_the_evaluated_head() {
        let sweep = closed_step(31, &[reviewed(1, 31, "ccc333")], LINE);
        assert_eq!(sweep.attributes[VERDICT], "reviewed");
        assert_eq!(sweep.attributes[REASON_SET], "judge_step_v2");
        assert_eq!(sweep.attributes[HEAD], "ccc333");
    }

    /// A posted verdict that survived a missing line: the raw class stays
    /// `none` (countable, #13521) with the verdict of record beside it, and
    /// a step with neither line nor write stays bare `none`.
    #[test]
    #[serial]
    fn a_missing_line_keeps_the_raw_none_class_with_the_verdict_beside_it() {
        let sweep = closed_step(31, &[verdict_write(1, 31, "approved", "aaa111")], "");
        assert_eq!(sweep.attributes["loom.step.outcome.class"], "none");
        assert!(!sweep.attributes.contains_key("loom.step.outcome.reason"));
        assert_eq!(sweep.attributes[VERDICT], "approved");
        assert_eq!(sweep.attributes[REASON_SET], "judge_v1");
        assert_eq!(sweep.attributes[HEAD], "aaa111");

        let sweep = closed_step(31, &[], "");
        assert_eq!(sweep.attributes["loom.step.outcome.class"], "none");
        for key in [VERDICT, REASON_SET, HEAD] {
            assert!(!sweep.attributes.contains_key(key), "{key} with nothing recorded");
        }
    }

    /// #14841: a real Claude Judge step's final reply — a review summary, the
    /// verdict posted, no outcome line (its session `echo`ed the line inside
    /// its last Bash call, which the captured output never includes). The
    /// close keeps the raw class `none`, the value the live window counts,
    /// with the verdict of record and the effective class beside it.
    #[test]
    #[serial]
    fn a_real_final_reply_without_the_line_closes_none_with_its_verdict_beside_it() {
        let capture = include_str!("fixtures/claude_judge_final_message_no_line.txt");
        // The fixture is one dispatch section: its header names another sweep,
        // so the replay takes the section's body alone.
        let section = capture.split_once('\n').expect("a header line").1;
        assert!(!section.contains("==== loom-daemon dispatch:"));
        let sweep =
            closed_step(4242, &[verdict_write(1, 4242, "changes_requested", "abc1234")], section);
        assert_eq!(sweep.status, SpanStatus::Ok, "it exited 0 after a full review");
        assert_eq!(sweep.attributes["loom.step.outcome.class"], "none");
        assert!(!sweep.attributes.contains_key("loom.step.outcome.reason"));
        assert_eq!(sweep.attributes["loom.step.outcome.effective_class"], "verdict");
        assert_eq!(sweep.attributes["loom.step.missing_outcome.reason"], "no_outcome_line");
        assert_eq!(sweep.attributes[VERDICT], "changes_requested");
        assert_eq!(sweep.attributes[REASON_SET], "judge_v1");
        assert_eq!(sweep.attributes[HEAD], "abc1234");
    }

    #[test]
    #[serial]
    fn command_diagnostic_alone_explains_the_missing_judge_outcome() {
        let section = include_str!("fixtures/claude_judge_unknown_command.txt");
        for diagnostic in [
            section.to_owned(),
            section.replace("/loom:judge", "/loom:judge 4242"),
            section.replace("Unknown command: /", "Unknown skill: "),
        ] {
            let sweep = closed_step(4242, &[], &diagnostic);
            assert_eq!(sweep.attributes["loom.step.outcome.class"], "none");
            assert_eq!(sweep.attributes["loom.step.missing_outcome.reason"], "command_unresolved");
        }
        for other in [
            section.replace("/loom:judge", "/loom:builder"),
            section.replace("/loom:judge", "/loom:judge 7"),
            section.replace("Unknown command", "Review completed.\nUnknown command"),
        ] {
            let sweep = closed_step(4242, &[], &other);
            assert_eq!(sweep.attributes["loom.step.missing_outcome.reason"], "no_outcome_line");
        }
    }

    /// A judge step with no verdict-class projection (here a noop line)
    /// closes without the verdict attributes, and a non-Judge role never
    /// carries them.
    #[test]
    #[serial]
    fn a_non_verdict_judge_step_and_other_roles_close_without_the_verdict() {
        let sweep = closed_step(
            31,
            &[],
            "LOOM_STEP_OUTCOME role=judge target=31 class=noop reason=already_judged\n",
        );
        assert_eq!(sweep.attributes["loom.step.outcome.class"], "noop");
        for key in [VERDICT, REASON_SET, HEAD] {
            assert!(!sweep.attributes.contains_key(key), "{key} on a noop");
        }
        // A doctor step with judge-shaped evidence projects nothing: the
        // verdict of record is the Judge projection alone.
        let root = tempfile::tempdir().unwrap();
        let staged = crate::observability::step_verdict::StagedStep {
            sweep_id: "step-doctor-31-1".into(),
            step: StepRole::Doctor,
            item: 31,
            end: StepEnd::Exited(Some(0)),
            log: root.path().join("none.log"),
            hold_auth_before: None,
        };
        assert_eq!(judge_verdict_of_record(staged, None), None);
    }
}

/// #16720: a Champion step writes a `CHAMPION-STEP` line, not a
/// `LOOM_STEP_OUTCOME` one; its close carries the same folded class and
/// reason its captain release reads, plus the bounded gate of a stop.
mod champion {
    use super::*;

    const CLASS: &str = "loom.step.outcome.class";
    const REASON: &str = "loom.step.outcome.reason";
    const GATE: &str = "loom.step.outcome.gate";

    fn close_with(
        line: Option<&StepOutcomeLine>,
        champion: Option<&StepOutcome>,
    ) -> TraceAttributes {
        let end = StepEnd::Exited(Some(0));
        let role = StepRole::ChampionMerge;
        let outcome = super::super::super::capture::tick_outcome(role, end, line);
        sweep_close(
            end, line, &outcome, role, None, None, None, None, None, false, None, None, None,
            champion, None,
        )
        .1
    }

    fn section(class: OutcomeClass, reason: &str, gate: Option<&str>) -> StepOutcome {
        StepOutcome {
            champion_gate: gate.map(str::to_string),
            ..StepOutcome::new(class, reason)
        }
    }

    #[test]
    fn a_champion_outcome_stamps_class_reason_and_gate() {
        let c = close_with(None, Some(&section(OutcomeClass::Verdict, "merged", None)));
        assert_eq!(c[CLASS], "verdict");
        assert_eq!(c[REASON], "merged");
        assert!(!c.contains_key(GATE));
        let c = close_with(None, Some(&section(OutcomeClass::Noop, "requeued", Some("merge_rc7"))));
        assert_eq!(c[CLASS], "noop");
        assert_eq!(c[REASON], "requeued");
        assert_eq!(c[GATE], "merge_rc7");
    }

    #[test]
    fn without_a_champion_outcome_the_close_reads_none() {
        let c = close_with(None, None);
        assert_eq!(c[CLASS], "none");
        for key in [REASON, GATE] {
            assert!(!c.contains_key(key), "{key} without an outcome");
        }
    }

    /// A `LOOM_STEP_OUTCOME` line, when there is one, stays the close's word.
    #[test]
    fn a_step_line_wins_over_a_champion_outcome() {
        let l = StepOutcomeLine {
            role: "champion".into(),
            target: 7,
            class: StepOutcomeClass::Failed,
            reason: "r".into(),
        };
        let c =
            close_with(Some(&l), Some(&section(OutcomeClass::Noop, "skipped", Some("ci_pending"))));
        assert_eq!(c[CLASS], "failed");
        assert_eq!(c[REASON], "r");
        assert!(!c.contains_key(GATE));
    }

    /// One ended Champion step whose log holds `body` after its own dispatch
    /// header: the drained close of its `loom.sweep`.
    fn closed_step(role: StepRole, item: u32, before: &str, body: &str) -> SpanRecord {
        let dir = tempfile::tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        traced(dir.path());
        let pid = dead_pid();
        let id = insert_step(&mut reg, item, role, pid);
        reg.entries.get_mut(&id).unwrap().runtime = "claude".into();
        let log = reg.compute_step_log_path(item, role);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!(
                "{before}==== loom-daemon dispatch: t sweep_id={id} item={item} step={role} ====\n{body}"
            ),
        )
        .unwrap();
        let span = open_sweep_span(dir.path(), &id, pid);
        reg.end_step(&id, item, role, Utc::now(), StepEnd::Exited(Some(0)), None);
        drop(span);
        let journal = Journal::for_context(&TraceStore::new(dir.path()).path(dir.path(), &id));
        drained(&journal)
            .into_iter()
            .find(|s| s.name == SpanName::Sweep)
            .unwrap()
    }

    #[test]
    fn a_champion_steps_end_closes_with_its_champion_line() {
        let m = StepRole::ChampionMerge;
        for (body, class, reason, gate) in [
            ("CHAMPION-STEP mode=pr item=7 outcome=merged\n", "verdict", "merged", None),
            ("CHAMPION-STEP mode=pr item=7 outcome=held\n", "noop", "held", None),
            (
                "CHAMPION-STEP mode=pr item=7 outcome=requeued reason=merge_rc7\n",
                "noop",
                "requeued",
                Some("merge_rc7"),
            ),
            (
                "CHAMPION-STEP mode=pr item=7 outcome=skipped reason=ci_pending\n",
                "noop",
                "skipped",
                Some("ci_pending"),
            ),
            (
                "`CHAMPION-STEP mode=pr item=7 outcome=held head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa`\n",
                "noop",
                "held",
                None,
            ),
            (
                "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_1\",\"type\":\"agent_message\",\"text\":\"Summary.\\n\\nCHAMPION-STEP mode=pr item=7 outcome=not-eligible\"}}\n",
                "refused",
                "not_eligible",
                None,
            ),
        ] {
            let a = closed_step(m, 7, "", body).attributes;
            assert_eq!(a[CLASS], class, "{body}");
            assert!(!a.contains_key("loom.step.missing_outcome.reason"));
            assert_eq!(a[REASON], reason, "{body}");
            assert_eq!(a.get(GATE).map(String::as_str), gate, "{body}");
        }
        let a = closed_step(
            StepRole::ChampionPromote,
            8,
            "",
            "CHAMPION-STEP mode=issue item=8 outcome=promoted\n",
        )
        .attributes;
        assert_eq!(a[CLASS], "verdict");
        assert_eq!(a[REASON], "promoted");
        assert!(!a.contains_key(GATE));
    }

    /// The gateway Collector keeps the gate on a span, as the daemon's own
    /// span allowlist does (the end-to-end case above drains through it).
    #[test]
    fn the_collector_keeps_the_gate() {
        let config = include_str!("../../../../defaults/observability/collector/config.yaml");
        assert!(config.contains(&format!("\"{GATE}\"")));
    }

    // Replay the launcher's own markers through the step close that records
    // the diagnosis.
    #[cfg(unix)]
    #[test]
    fn claude_command_errors_survive_direct_and_retry_launcher_framing() {
        use std::{fs, path::Path, process::Command};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
        fs::create_dir(dir.join(".loom")).unwrap();
        std::os::unix::fs::symlink(&scripts, dir.join(".loom/scripts")).unwrap();
        crate::exec_test_support::write_executable(&dir.join("curl"), "#!/bin/sh\nexit 0\n");
        crate::exec_test_support::write_executable(&dir.join("claude"), "#!/bin/sh\ncat reply\n");
        let log = dir.join("output");
        for role in [StepRole::Judge, StepRole::ChampionMerge] {
            let diagnostic = format!("Unknown command: /loom:{}", role.role_name());
            for wrapper in [false, true] {
                for (reply, reason) in [
                    (diagnostic.clone(), "command_unresolved"),
                    (format!("The review mentioned this error:\n{diagnostic}"), "no_outcome_line"),
                ] {
                    fs::write(dir.join("reply"), format!("{reply}\n")).unwrap();
                    let sink = fs::File::create(&log).unwrap();
                    let mut launch = Command::new(scripts.join("spawn-claude.sh"));
                    if wrapper {
                        launch.arg("--use-wrapper");
                    }
                    let status = launch
                        .arg("-p")
                        .arg(role.prompt(7))
                        .current_dir(dir)
                        .env_clear()
                        .env("HOME", dir)
                        .env("TMPDIR", dir)
                        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
                        .env("LOOM_WORKSPACE", dir)
                        .env("LOOM_SPAWN_NO_EXPORT", "1")
                        .env("LOOM_SWEEP_NICE", "0")
                        .env("LOOM_SHEPHERD_TASK_ID", "test")
                        .stdout(sink.try_clone().unwrap())
                        .stderr(sink)
                        .status()
                        .unwrap();
                    let body = fs::read_to_string(&log).unwrap();
                    assert!(status.success(), "{body}");
                    let close = closed_step(role, 7, "", &body);
                    assert_eq!(
                        close.attributes["loom.step.missing_outcome.reason"], reason,
                        "{body}"
                    );
                }
            }
        }
    }

    #[test]
    fn claude_command_errors_accept_only_a_repeated_diagnostic_from_capture() {
        let role = StepRole::ChampionMerge;
        let diagnostic = "Unknown command: /loom:champion";
        let launch = "# LOOM_CLI_START runtime=claude stdout_capture=fixture capture_lines=1";
        let capture = format!(
            "# LOOM_CLAUDE_STDOUT_BEGIN fixture\n{diagnostic}\n# LOOM_CLAUDE_STDOUT_END fixture"
        );
        for (reply, reason) in [
            (diagnostic.to_string(), "command_unresolved"),
            (format!("The review quoted this error:\n{diagnostic}"), "no_outcome_line"),
        ] {
            let body = format!("{launch}\n{reply}\n\n{capture}\n");
            assert_eq!(
                closed_step(role, 7, "", &body).attributes["loom.step.missing_outcome.reason"],
                reason
            );
        }
    }

    /// An earlier dispatch's `merged` is not this step's: its own section
    /// wrote no line, so it closes `none` with no reason and no gate.
    #[test]
    fn an_earlier_dispatchs_line_is_not_this_steps_outcome() {
        let before = "==== loom-daemon dispatch: t sweep_id=old item=7 step=champion_merge ====\n\
                      CHAMPION-STEP mode=pr item=7 outcome=merged\n";
        let before =
            format!("{before}# LOOM_CLI_START runtime=claude\nUnknown command: /loom:champion\n");
        let a = closed_step(StepRole::ChampionMerge, 7, &before, "no line here\n").attributes;
        assert_eq!(a["loom.step.missing_outcome.reason"], "no_outcome_line");
        assert_eq!(a[CLASS], "none");
        for key in [REASON, GATE] {
            assert!(!a.contains_key(key), "{key}");
        }
    }
}

/// #16802: a Builder step that was escalated to Codex says so on its
/// `loom.sweep` close — from which route, on how many failures — under keys
/// the exporter keeps; an ordinary step's close carries none of them.
#[test]
fn an_escalated_steps_close_says_what_pinned_it() {
    use crate::step_dispatch::glm_escalation::Escalation;
    let escalation = Escalation {
        from: "opencode".to_string(),
        failures: 2,
    };
    let outcome = super::super::capture::tick_outcome(StepRole::Builder, StepEnd::TimedOut, None);
    let close = |escalation| {
        sweep_close(
            StepEnd::TimedOut,
            None,
            &outcome,
            StepRole::Builder,
            Some("codex"),
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
            None,
            escalation,
        )
        .1
    };
    let escalated = close(Some(&escalation));
    assert_eq!(escalated["loom.runtime"], "codex");
    assert_eq!(escalated["loom.role_draw.escalated"], "true");
    assert_eq!(escalated["loom.role_draw.escalated_from"], "opencode");
    assert_eq!(escalated["loom.role_draw.escalated_failures"], "2");
    // The outcome rides beside it, so a reader scores escalated runs by result.
    assert_eq!(escalated["loom.failure_class"], "timeout-ceiling");
    for key in [
        "loom.role_draw.escalated",
        "loom.role_draw.escalated_from",
        "loom.role_draw.escalated_failures",
    ] {
        assert!(
            crate::observability::lifecycle::role_draw::KEYS.contains(&key),
            "{key} is dropped at export"
        );
        assert!(!close(None).contains_key(key), "{key} on an ordinary close");
    }
}

/// #18035: what the step-end pass removed is on the step's `loom.sweep`
/// close, past the export allowlist: the run target dir and the step scratch.
#[test]
fn a_steps_close_carries_the_bytes_its_end_reclaimed() {
    let tmp = tempfile::tempdir().unwrap();
    // Nested, so the scratch root beside the checkout is in the tempdir too.
    let root = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&root).unwrap();
    // A host temp base the checkout is not inside, so it can have scratch.
    let host_tmp = root.with_file_name("host-tmp");
    std::fs::create_dir(&host_tmp).unwrap();
    crate::forge_etag_store::set_test_tmpdir(Some(host_tmp));
    let (mut reg, _) = fixture_registry(&root);
    traced(&root);
    let pid = dead_pid();
    let id = insert_step(&mut reg, 18_035, StepRole::Judge, pid);
    let journal = open_sweep_span(&root, &id, pid);

    let target = crate::run_target_dir::planned_for(&root, "judge", "x");
    crate::run_target_dir::provision(&target, pid).unwrap();
    std::fs::write(target.join("lib.rlib"), [0; 4096]).unwrap();
    let scratch = crate::step_scratch::provision(&root, pid, 1).unwrap();
    std::fs::write(scratch.join("body.md"), [0; 100]).unwrap();

    reg.on_sweep_process_end(&id, pid, None);
    reg.end_step(&id, 18_035, StepRole::Judge, Utc::now(), StepEnd::Exited(Some(0)), None);

    crate::forge_etag_store::set_test_tmpdir(None);
    let spans = drained(&journal);
    let bytes = |key: &str| spans[0].attributes[key].parse::<u64>().unwrap();
    assert!(bytes("loom.step.reclaimed.run_target_bytes") >= 4096);
    assert!(bytes("loom.step.reclaimed.scratch_bytes") >= 100);
}

#[test]
fn a_private_seat_steps_close_carries_the_bytes_reported_by_its_worker_trailer() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&root).unwrap();
    let (mut reg, _) = fixture_registry(&root);
    traced(&root);
    let pid = dead_pid();
    let id = insert_step(&mut reg, 18_036, StepRole::Builder, pid);
    let journal = open_sweep_span(&root, &id, pid);

    let log_path = reg.compute_step_log_path(18_036, StepRole::Builder);
    std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    std::fs::write(
        &log_path,
        format!(
            "==== loom-daemon dispatch: t sweep_id={id} item=18036 step=builder ====\n\
             # LOOM_CLI_START runtime=codex output_format=text\n\
             LOOM_STEP_OUTCOME role=builder target=18036 class=verdict reason=pr_opened\n\
             session-exec: stripped 1048576 bytes (4 Cargo profile folder(s)) from /workspace/repo/.loom/worktrees/issue-18036/target\n\
             # LOOM_SEAT_STEP_RECLAIMED run_target_bytes=8388608 scratch_bytes=4096\n"
        ),
    )
    .unwrap();

    reg.end_step(&id, 18_036, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(0)), None);

    let spans = drained(&journal);
    assert_eq!(spans[0].attributes["loom.step.outcome.class"], "verdict");
    assert_eq!(spans[0].attributes["loom.step.outcome.reason"], "pr_opened");
    assert_eq!(spans[0].attributes["loom.step.reclaimed.run_target_bytes"], "8388608");
    assert_eq!(spans[0].attributes["loom.step.reclaimed.scratch_bytes"], "4096");
}
