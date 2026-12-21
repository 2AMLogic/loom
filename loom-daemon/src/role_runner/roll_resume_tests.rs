//! Role-run resume tests (#10832): the real role launcher behind a fake spawn
//! script and a fake `gh`.

use super::*;
use crate::roll_pause::claim_breadcrumb::ClaimBreadcrumb;
use crate::sweep_registry::test_support::{wait_for_condition, wait_for_contents};
use serial_test::serial;
use std::os::unix::fs::PermissionsExt;

const SID: &str = "4910f978-64b9-4654-942a-dae6514e859c";
const OLD: &str = "role-judge-20261007T164012Z-aaaaaaaa";

fn write_config(root: &Path, body: &str) {
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::write(root.join(".loom/config.json"), body).unwrap();
}

fn enabled(root: &Path, roles: &str) {
    write_config(
        root,
        &format!(r#"{{"autonomous":{{"roleRunner":{{"enabled":true,"roles":[{roles}]}}}}}}"#),
    );
}

/// A spawn script that records its argv and resume environment, then runs
/// until `release` exists.
fn spawn_script(root: &Path, record: &Path, release: &Path, exit: i32) -> PathBuf {
    let script = root.join("fake-role-spawn.sh");
    std::fs::write(
        &script,
        format!(
            "#!/usr/bin/env bash\n{{\n  printf 'argv: %s\\n' \"$*\"\n  for v in \
             LOOM_RESUME_SESSION_ID LOOM_RESUME_PROMPT LOOM_CLAUDE_SESSION_ID LOOM_DAEMON_ITEM_ID; \
             do\n    printf '%s=%s\\n' \"$v\" \"${{!v-unset}}\"\n  done\n  printf 'done\\n'\n}} >> \
             \"{}\"\nwhile [ ! -e \"{}\" ]; do sleep 0.05; done\nexit {exit}\n",
            record.display(),
            release.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    if let Ok(f) = std::fs::File::open(&script) {
        let _ = f.sync_all();
    }
    script
}

fn launch_of(role: &str) -> RollResumeLaunch {
    RollResumeLaunch {
        runtime: "claude".to_string(),
        session_id: SID.to_string(),
        prompt: "Loom: this session was paused for a daemon roll".to_string(),
        resume_of: OLD.replace("judge", role),
        resume_count: 1,
        agent_started_at: Some("2026-10-07T16:40:12+00:00".to_string()),
        ..RollResumeLaunch::default()
    }
}

fn spec(root: &Path, role: &str, script: &Path, gh: &Path) -> RoleResumeSpec {
    RoleResumeSpec {
        root: root.to_path_buf(),
        role: role.to_string(),
        launch: launch_of(role),
        timeout_remaining: Some(Duration::from_secs(120)),
        holds_issue_creation_mutex: false,
        spawn_bin: Some(script.to_path_buf()),
        gh_bin: Some(gh.to_path_buf()),
    }
}

/// AC: a paused role run is resumed from its saved session with the
/// in-progress guard seeded, the issue-creation mutex seeded when it held it,
/// its claim breadcrumb carried, and its first start kept.
#[test]
#[serial]
fn a_paused_role_run_is_resumed_with_its_guard_mutex_and_breadcrumb_seeded() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    enabled(&root, r#""champion","judge""#);
    let ws = crate::write_scope_test_support::WritableRoot::register(&root);
    let (record, release) = (root.join("record.log"), root.join("release"));
    let script = spawn_script(&root, &record, &release, 0);
    let mut spec = spec(&root, "champion", &script, &ws.gh);
    spec.holds_issue_creation_mutex = true;
    // The paused run had taken a claim.
    let old_dir = crate::roll_pause::item_dir(
        &crate::roll_pause::default_pause_root(&root),
        &spec.launch.resume_of,
    );
    let claim = ClaimBreadcrumb {
        label: "loom:reviewing".to_string(),
        on: "pr".to_string(),
        number: 599,
        at: None,
    };
    claim_breadcrumb::write(&old_dir, &claim).unwrap();
    let in_progress = new_in_progress_guard();
    let mutex = crate::issue_creation_mutex::IssueCreationMutex::for_root(&root);

    let mut handle = launch(&spec, &in_progress, Duration::from_secs(60)).expect("it resumes");

    assert_eq!(handle.state(), RoleResumeState::Running);
    assert!(
        handle.item_id.starts_with("role-champion-") && handle.item_id != spec.launch.resume_of
    );
    assert!(handle.pid.is_some());
    // No second run of the role may start beside it.
    assert!(in_progress
        .lock()
        .unwrap()
        .contains(&(root.clone(), "champion", 0)));
    let second = launch(&spec, &in_progress, Duration::from_secs(5)).unwrap_err();
    assert_eq!(second.reason, "guard-refused:role-in-progress", "{second}");
    // Nor an issue-creating burst interleave with the one it was in.
    assert!(mutex.is_held(), "the issue-creation mutex is seeded as held");
    assert!(mutex
        .try_acquire(crate::issue_creation_mutex::ARCHITECT_PROPOSAL)
        .is_none());
    // The claim it took travels with it.
    let new_dir =
        crate::roll_pause::item_dir(&crate::roll_pause::default_pause_root(&root), &handle.item_id);
    assert_eq!(claim_breadcrumb::read(&new_dir), Some(claim));
    // It is listed for the next roll with its lineage and first start.
    let run = crate::roll_pause::live_runs::snapshot()
        .into_iter()
        .find(|r| r.item_id == handle.item_id)
        .expect("the resumed run is a live run");
    assert_eq!(run.claude_session_id.as_deref(), Some(SID));
    assert_eq!(run.started_at.to_rfc3339(), "2026-10-07T16:40:12+00:00");
    assert_eq!(
        run.timeout,
        Duration::from_secs(120),
        "the time it had left, not a fresh budget"
    );
    let lineage = run.resume.expect("its lineage");
    assert_eq!(
        (lineage.resume_of.as_str(), lineage.resume_count),
        (spec.launch.resume_of.as_str(), 1)
    );

    assert!(wait_for_contents(&record, "done", 60_000));
    let recorded = std::fs::read_to_string(&record).unwrap();
    assert!(recorded.contains("argv: -p "), "print mode, no prompt: {recorded}");
    assert!(!recorded.contains("/loom:"), "a resume passes no role prompt: {recorded}");
    assert!(recorded.contains(&format!("LOOM_RESUME_SESSION_ID={SID}")), "{recorded}");
    assert!(recorded.contains("LOOM_CLAUDE_SESSION_ID=unset"), "{recorded}");
    assert!(
        recorded.contains(&format!("LOOM_DAEMON_ITEM_ID={}", handle.item_id)),
        "{recorded}"
    );

    // When the run ends, everything it held is released.
    std::fs::write(&release, "").unwrap();
    assert!(wait_for_condition(60_000, || handle.state() != RoleResumeState::Running));
    assert_eq!(handle.state(), RoleResumeState::Succeeded);
    assert!(wait_for_condition(20_000, || in_progress.lock().unwrap().is_empty()));
    assert!(wait_for_condition(20_000, || !mutex.is_held()));
}

/// A resumed run that exits non-zero is reported as failed, for the requeue.
#[test]
#[serial]
fn a_resumed_role_run_that_fails_reports_how() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    enabled(&root, r#""judge""#);
    let ws = crate::write_scope_test_support::WritableRoot::register(&root);
    let (record, release) = (root.join("record.log"), root.join("release"));
    std::fs::write(&release, "").unwrap(); // exits at once
    let script = spawn_script(&root, &record, &release, 3);
    let in_progress = new_in_progress_guard();
    match launch(&spec(&root, "judge", &script, &ws.gh), &in_progress, Duration::from_secs(60)) {
        // Either the poll saw the live run first, or it had already ended.
        Ok(mut handle) => {
            assert!(wait_for_condition(60_000, || handle.state() != RoleResumeState::Running));
            assert!(matches!(handle.state(), RoleResumeState::Failed(_)));
        }
        Err(refusal) => assert_eq!(refusal.reason, REASON_RESUME_FAILED, "{refusal}"),
    }
    assert!(wait_for_condition(20_000, || in_progress.lock().unwrap().is_empty()));
}

/// §9 `role-disabled`: the runner is off, or the role is no longer listed.
#[test]
#[serial]
fn a_role_that_is_no_longer_enabled_is_not_resumed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    if std::env::var(ROLE_RUNNER_ENABLE_ENV).is_ok() {
        return; // the host-wide switch would decide instead of the config
    }
    write_config(&root, r#"{"autonomous":{"roleRunner":{"enabled":false}}}"#);
    let off = enabled_role(&root, "judge").unwrap_err();
    assert_eq!(off.reason, REASON_ROLE_DISABLED, "{off}");
    enabled(&root, r#""curator""#);
    let unlisted = enabled_role(&root, "judge").unwrap_err();
    assert_eq!(unlisted.reason, REASON_ROLE_DISABLED, "{unlisted}");
    assert_eq!(enabled_role(&root, "curator").unwrap(), "curator");
    assert_eq!(enabled_role(&root, "Curator").unwrap(), "curator", "the static name");

    // A disabled role is refused before anything is seeded or spawned.
    let in_progress = new_in_progress_guard();
    let script = root.join("never-run.sh");
    let refusal =
        launch(&spec(&root, "judge", &script, &script), &in_progress, Duration::from_secs(5))
            .unwrap_err();
    assert_eq!(refusal.reason, REASON_ROLE_DISABLED);
    assert!(in_progress.lock().unwrap().is_empty());
}

/// A session of one runtime is never resumed on another.
#[test]
fn a_resume_is_refused_when_the_role_now_resolves_to_another_runtime() {
    let resume = RoleRollResume {
        launch: RollResumeLaunch {
            runtime: "codex".to_string(),
            ..launch_of("judge")
        },
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    // No admission is the default Claude path.
    let why = resume.refuse(None).expect("codex session, claude launch");
    assert!(why.contains("codex") && why.contains("claude"), "{why}");
    let claude = RoleRollResume {
        launch: launch_of("judge"),
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    assert_eq!(claude.refuse(None), None);
    claude.cancelled.store(true, AtomicOrdering::SeqCst);
    assert!(claude.refuse(None).unwrap().contains("cancelled"));
}

/// The requeue half: the claim label is removed and the reason is posted on
/// the PR the breadcrumb names; a root this installation may not write to is
/// refused.
#[test]
#[serial]
fn releasing_a_role_claim_removes_its_label_and_says_why() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let log = root.join("gh.log");
    let inner = root.join("inner-gh.sh");
    std::fs::write(
        &inner,
        format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ws = crate::write_scope_test_support::WritableRoot::register_with_gh(&root, &inner);
    let claim = ClaimBreadcrumb {
        label: "loom:treating".to_string(),
        on: "pr".to_string(),
        number: 588,
        at: None,
    };
    release_claim(&root, &ws.gh, &claim, "requeued: role-disabled").unwrap();
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("pr edit 588 --remove-label loom:treating"), "{calls}");
    assert!(calls.contains("pr comment 588 --body requeued: role-disabled"), "{calls}");

    let read_only = tempfile::tempdir().unwrap();
    let ro = crate::write_scope_test_support::WritableRoot::read_only(read_only.path(), None);
    let refused = release_claim(read_only.path(), &ro.gh, &claim, "x").unwrap_err();
    assert!(refused.contains("write scope refused"), "{refused}");
}

/// A role claim is given back only while it is still the paused run's: a
/// `labeled` event later than the run's stop is someone else's claim. Clock
/// slack and an unreadable timeline leave it the run's (fail open, like the
/// sweep path's lease probe).
#[test]
fn a_role_claim_relabeled_after_the_stop_is_not_the_paused_runs() {
    let claim = ClaimBreadcrumb {
        label: "loom:reviewing".to_string(),
        on: "pr".to_string(),
        number: 77,
        at: None,
    };
    let stop = chrono::Utc::now();
    let secs = chrono::Duration::seconds;
    let why = relabeled_since(&claim, Some(stop + secs(600)), stop).unwrap_err();
    assert!(why.contains("loom:reviewing") && why.contains("#77"), "{why}");
    relabeled_since(&claim, Some(stop - secs(600)), stop).unwrap();
    relabeled_since(&claim, Some(stop + secs(RECLAIM_SLACK_SECS)), stop).unwrap();
    relabeled_since(&claim, None, stop).unwrap();
    // No stop time and no breadcrumb time: nothing to compare with.
    claim_still_ours(Path::new("/nonexistent"), Path::new("/bin/false"), &claim, None).unwrap();
}

// ------------------------------------------------------------------------
// Close-of-tick telemetry on a resumed tick (#15920)
// ------------------------------------------------------------------------

/// Point a resumed tick's telemetry reads at `tmp`: the role-tick journal at
/// its default path under the root (no host override), and a private Claude
/// projects dir, so the emit's transcript scan never reads the host's own.
fn stage_tick_env(tmp: &Path) -> crate::env_test_support::EnvGuard {
    let config = tmp.join("claude-config");
    std::fs::create_dir_all(&config).unwrap();
    crate::env_test_support::EnvGuard::set("CLAUDE_CONFIG_DIR", &config)
        .and_set(crate::sweep_outcomes::ROLE_TICK_TELEMETRY_JOURNAL_PATH_ENV, None)
}

/// The `role_tick.outcome` records written to `root`'s role-tick journal.
fn tick_records(root: &Path) -> Vec<crate::telemetry::RoleTickOutcomeRecord> {
    crate::sweep_outcomes::read_all_role_tick_outcomes(
        &crate::sweep_outcomes::default_role_tick_telemetry_path(root),
    )
}

/// Wait for a resumed run to end, whether `launch` handed back a handle still
/// running, one that had already ended, or reported the failure itself.
fn settled(launched: std::result::Result<RoleResumeHandle, RollResumeRefusal>) -> RoleResumeState {
    match launched {
        Ok(mut handle) => {
            assert!(wait_for_condition(60_000, || handle.state() != RoleResumeState::Running));
            handle.state()
        }
        Err(refusal) => {
            assert_eq!(refusal.reason, REASON_RESUME_FAILED, "{refusal}");
            RoleResumeState::Failed(refusal.detail)
        }
    }
}

/// AC: a resumed tick closes its telemetry as a live tick does — exactly one
/// `role_tick.outcome` record for the role, carrying the launch the
/// invocation resolved rather than the bare outcome — while the handle still
/// receives that same outcome.
#[test]
#[serial]
fn a_resumed_role_run_writes_its_tick_outcome_record() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    enabled(&root, r#""judge""#);
    let _env = stage_tick_env(tmp.path());
    let ws = crate::write_scope_test_support::WritableRoot::register(&root);
    let (record, release) = (root.join("record.log"), root.join("release"));
    std::fs::write(&release, "").unwrap(); // exits at once
    let script = spawn_script(&root, &record, &release, 0);
    let in_progress = new_in_progress_guard();

    let launched =
        launch(&spec(&root, "judge", &script, &ws.gh), &in_progress, Duration::from_secs(60));

    assert_eq!(
        settled(launched),
        RoleResumeState::Succeeded,
        "the handle still gets its outcome"
    );
    let records = tick_records(&root);
    assert_eq!(records.len(), 1, "exactly one role_tick.outcome record");
    assert_eq!(records[0].role, "judge");
    assert_eq!(records[0].result, crate::telemetry::RoleTickResult::Success);
    assert!(
        records[0].model.is_some(),
        "the emit carried the launch the invocation resolved"
    );
    assert!(wait_for_condition(20_000, || in_progress.lock().unwrap().is_empty()));
}

/// AC: a resumed run that ends in failure writes the same single record, and
/// the handle still reports how it failed.
#[test]
#[serial]
fn a_resumed_role_run_that_fails_writes_its_tick_outcome_record() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    enabled(&root, r#""judge""#);
    let _env = stage_tick_env(tmp.path());
    let ws = crate::write_scope_test_support::WritableRoot::register(&root);
    let (record, release) = (root.join("record.log"), root.join("release"));
    std::fs::write(&release, "").unwrap(); // exits at once
    let script = spawn_script(&root, &record, &release, 3);
    let in_progress = new_in_progress_guard();

    let launched =
        launch(&spec(&root, "judge", &script, &ws.gh), &in_progress, Duration::from_secs(60));

    assert!(
        matches!(settled(launched), RoleResumeState::Failed(_)),
        "the handle still reports the failure"
    );
    let records = tick_records(&root);
    assert_eq!(records.len(), 1, "exactly one role_tick.outcome record");
    assert_eq!(records[0].role, "judge");
    assert_eq!(records[0].result, crate::telemetry::RoleTickResult::Failure);
    assert!(records[0].detail.is_some(), "the record says how it failed");
    assert!(wait_for_condition(20_000, || in_progress.lock().unwrap().is_empty()));
}

/// AC: a resume refused before anything is spawned still emits, carrying the
/// class its refusal site noted — the unlaunched half of the capture, not
/// just the outcome.
#[test]
#[serial]
fn a_resume_refused_before_its_spawn_writes_an_unlaunched_outcome_record() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    enabled(&root, r#""judge""#);
    let _env = stage_tick_env(tmp.path());
    let ws = crate::write_scope_test_support::WritableRoot::register(&root);
    let (record, release) = (root.join("record.log"), root.join("release"));
    let script = spawn_script(&root, &record, &release, 0);
    let in_progress = new_in_progress_guard();
    // The saved session belongs to another runtime than the one the role
    // resolves to (`spawn_bin` makes that `claude`).
    let mut spec = spec(&root, "judge", &script, &ws.gh);
    spec.launch.runtime = "opencode".to_string();

    let launched = launch(&spec, &in_progress, Duration::from_secs(60));

    assert!(matches!(settled(launched), RoleResumeState::Failed(_)));
    let records = tick_records(&root);
    assert_eq!(records.len(), 1, "exactly one role_tick.outcome record");
    assert_eq!(records[0].role, "judge");
    assert_eq!(records[0].result, crate::telemetry::RoleTickResult::Failure);
    assert_eq!(records[0].failure_class.as_deref(), Some("resume-refused"));
    assert!(!record.exists(), "nothing was spawned");
}

/// A spawn script standing in for a resumed Claude session, well enough for
/// the tick's usage read: it lands a transcript for the role during the tick
/// — the head names `/loom:judge`, one assistant record carries usage — then
/// exits 0. The stamp is microsecond precision (six fractional digits, which
/// `parse_from_rfc3339` accepts): the tick's window opens at a nanosecond
/// `started_at`, so a millisecond-truncated stamp could sort *before* the
/// window and be excluded. A microsecond is far below the cost of spawning
/// this script, so that hazard stays structurally absent rather than
/// improbable (#15920 review). The clock is perl's, not `date +%N`: `%N` is
/// GNU-only, and BSD `date` emits a literal `N` that `parse_from_rfc3339`
/// rejects (#15940).
fn transcript_spawn_script(root: &Path, transcript: &Path) -> PathBuf {
    let script = root.join("fake-role-transcript-spawn.sh");
    std::fs::write(
        &script,
        format!(
            "#!/usr/bin/env bash\nmkdir -p \"{}\"\nts=$(perl -MTime::HiRes=gettimeofday \
             -MPOSIX=strftime -e 'my ($s, $us) = gettimeofday; printf \"%s.%06dZ\", \
             strftime(\"%Y-%m-%dT%H:%M:%S\", gmtime($s)), $us')\ncat > \
             \"{}\" <<EOF\n{{\"type\":\"user\",\"timestamp\":\"$ts\",\"message\":{{\"role\":\"user\",\
             \"content\":\"<command-message>loom:judge</command-message>\\n<command-name>/loom:judge</\
             command-name>\\n<command-args></command-args>\"}}}}\n{{\"type\":\"assistant\",\
             \"timestamp\":\"$ts\",\"message\":{{\"model\":\"claude-sonnet-5\",\"usage\":{{\
             \"input_tokens\":900,\"output_tokens\":120}}}}}}\nEOF\nexit 0\n",
            transcript.parent().unwrap().display(),
            transcript.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// AC (#15940): the stamp must not lean on GNU `date`. Under a `date` that,
/// like BSD's, has no `%N`, the transcript the script lands still parses as
/// RFC 3339 at microsecond precision and still reads the live UTC clock.
#[test]
fn transcript_spawn_script_stamps_a_parseable_timestamp_under_bsd_date() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let transcript = root.join("projects").join("p").join(format!("{SID}.jsonl"));
    let script = transcript_spawn_script(&root, &transcript);
    let bin = root.join("bsd-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let shim = bin.join("date");
    std::fs::write(
        &shim,
        r#"#!/usr/bin/env bash
exec /bin/date "${@//%N/N}"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();

    let before = chrono::Utc::now();
    let status = std::process::Command::new(&script)
        .env("PATH", path)
        .status()
        .unwrap();
    let after = chrono::Utc::now();
    assert!(status.success(), "the spawn script exits 0");

    let stamps: Vec<String> = std::fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .map(|line| {
            let obj: serde_json::Value = serde_json::from_str(line).unwrap();
            obj["timestamp"]
                .as_str()
                .expect("a timestamp field")
                .to_string()
        })
        .collect();
    assert_eq!(stamps.len(), 2, "both transcript records are stamped");
    for stamp in &stamps {
        let parsed = chrono::DateTime::parse_from_rfc3339(stamp)
            .unwrap_or_else(|e| panic!("RFC 3339 stamp under BSD date, got {stamp:?}: {e}"))
            .with_timezone(&chrono::Utc);
        let fractional = stamp
            .split_once('.')
            .map(|(_, tail)| tail.trim_end_matches('Z'))
            .unwrap_or("");
        assert_eq!(fractional.len(), 6, "microsecond precision, got {stamp:?}");
        assert!(fractional.bytes().all(|b| b.is_ascii_digit()), "digits only, got {stamp:?}");
        assert!(
            parsed >= before && parsed <= after,
            "the live UTC clock: {stamp:?} vs [{before}, {after}]"
        );
    }
}

/// What the tick's usage read had to work with, for a failed attribution:
/// the record's window, the transcript the fixture wrote (listing, mtime,
/// contents), the env the read resolves its projects dir from, and the role
/// log the usage runtime is read from. A red here names its own cause rather
/// than leaving a `None` to be guessed at (#15920 review).
fn attribution_evidence(
    root: &Path,
    transcript: &Path,
    record: &crate::telemetry::RoleTickOutcomeRecord,
) -> String {
    let dir = transcript.parent().unwrap();
    let listing = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| {
                    let mtime = e.metadata().and_then(|m| m.modified()).ok();
                    format!("{} mtime={mtime:?}", e.path().display())
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let role_log = crate::role_runner::role_log_path(&root.join(".loom").join("logs"), "judge");
    format!(
        "record: started_at={} duration_sec={} result={:?} runtime={:?}\n\
         now={}\n\
         CLAUDE_CONFIG_DIR={:?} projects_dir={:?} slug={}\n\
         transcript dir {}: {listing:?}\n\
         transcript contents: {:?}\n\
         role log ({}): {:?}",
        record.started_at.to_rfc3339(),
        record.duration_sec,
        record.result,
        record.runtime,
        chrono::Utc::now().to_rfc3339(),
        std::env::var_os("CLAUDE_CONFIG_DIR"),
        crate::transcript_tokens::claude_projects_dir(),
        crate::transcript_tokens::project_slug(root),
        dir.display(),
        std::fs::read_to_string(transcript),
        role_log.display(),
        std::fs::read_to_string(&role_log),
    )
}

/// AC: with tracing on, the record is joined to the resumed tick's own
/// `loom.role_attempt` root — which still carries the #11263 lineage — the
/// usage the session spent lands as a `loom.runtime.usage` span under that
/// root, and the join entry the launch opened is closed.
#[test]
#[serial]
fn a_resumed_tick_closes_its_trace_join_entry_and_keeps_its_lineage() {
    use crate::telemetry::trace::{journal::Journal, store::TraceStore, SpanName, SpanRecord};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    enabled(&root, r#""judge""#);
    let _env = stage_tick_env(tmp.path());
    // Tracing on, pointed at an exporter nothing listens on: the spans land
    // in the local journals; nothing is sent.
    let _enabled =
        crate::env_test_support::EnvGuard::set(crate::observability::ENABLED_ENV, "true");
    let _endpoint = crate::env_test_support::EnvGuard::set(
        crate::observability::ENDPOINT_ENV,
        "http://127.0.0.1:4318",
    );
    let _exporter =
        crate::env_test_support::EnvGuard::set(crate::observability::EXPORTER_ENV, "otlp");
    let ws = crate::write_scope_test_support::WritableRoot::register(&root);
    let transcript = crate::transcript_tokens::claude_projects_dir()
        .expect("CLAUDE_CONFIG_DIR names the staged projects dir")
        .join(crate::transcript_tokens::project_slug(&root))
        .join("4910f978-64b9-4654-942a-dae6514e859c.jsonl");
    let script = transcript_spawn_script(&root, &transcript);
    let in_progress = new_in_progress_guard();
    let spec = spec(&root, "judge", &script, &ws.gh);

    let launched = launch(&spec, &in_progress, Duration::from_secs(60));

    assert_eq!(settled(launched), RoleResumeState::Succeeded);
    let records = tick_records(&root);
    assert_eq!(records.len(), 1, "exactly one role_tick.outcome record");
    let usage = records[0].tokens_by_model.as_deref().unwrap_or_else(|| {
        panic!(
            "the session's own tokens are attributed to the tick\n{}",
            attribution_evidence(&root, &transcript, &records[0])
        )
    });
    assert_eq!(usage.len(), 1);
    assert_eq!((usage[0].input, usage[0].output), (900, 120));
    // The tick's spans: the one journal this fresh root's trace store holds.
    let store = TraceStore::new(&root);
    let spans: Vec<SpanRecord> = std::fs::read_dir(store.path(&root, "").parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .flat_map(|path| Journal::for_context(&path).completed().unwrap())
        .collect();
    let attempt = spans
        .iter()
        .find(|span| span.name == SpanName::RoleAttempt && span.parent_span_id.is_none())
        .expect("the resumed tick's loom.role_attempt root");
    assert_eq!(attempt.attributes["loom.role"], "judge");
    let resumed_from = crate::observability::lifecycle::roll_interruption::RESUMED_FROM;
    assert_eq!(
        attempt.attributes[resumed_from].as_str(),
        spec.launch.resume_of,
        "#11263: the resumed attempt still names the run it continues"
    );
    let usage_spans: Vec<_> = spans
        .iter()
        .filter(|span| {
            span.parent_span_id.as_ref() == Some(&attempt.context.span_id)
                && span.name == SpanName::RuntimeUsage
        })
        .collect();
    assert_eq!(usage_spans.len(), 1, "one loom.runtime.usage span under the tick root");
    assert_eq!(usage_spans[0].attributes["loom.role"], "judge");
    assert_eq!(usage_spans[0].attributes["loom.tokens.total"], "1020");
    let joined = crate::sweep_outcomes::read_all_outcome_telemetry(
        &crate::sweep_outcomes::default_role_tick_telemetry_path(&root),
    )
    .into_iter()
    .find_map(|envelope| match envelope.record {
        crate::telemetry::TelemetryRecord::RoleTickOutcome(_) => envelope.trace_context,
        _ => None,
    });
    assert_eq!(joined, Some(attempt.context.clone()), "the record names the root");
    let entry: crate::observability::runtime_usage::join::JoinEntry = serde_json::from_slice(
        &std::fs::read(
            root.join(crate::observability::runtime_usage::join::JOIN_DIR)
                .join(format!(
                    "{}-{}.json",
                    attempt.context.trace_id.as_str(),
                    attempt.context.span_id.as_str()
                )),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(entry.role.as_deref(), Some("judge"));
    assert!(entry.ended_at.is_some(), "the emit closed the join entry");
    assert!(wait_for_condition(20_000, || in_progress.lock().unwrap().is_empty()));
}

/// A resume refused before its thread exists ran no tick, so it emits none.
#[test]
#[serial]
fn a_resume_refused_before_its_thread_writes_no_outcome_record() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    enabled(&root, r#""curator""#); // `judge` is no longer listed
    let _env = stage_tick_env(tmp.path());
    let ws = crate::write_scope_test_support::WritableRoot::register(&root);
    let (record, release) = (root.join("record.log"), root.join("release"));
    let script = spawn_script(&root, &record, &release, 0);
    let in_progress = new_in_progress_guard();

    let refusal =
        launch(&spec(&root, "judge", &script, &ws.gh), &in_progress, Duration::from_secs(5))
            .unwrap_err();

    assert_eq!(refusal.reason, REASON_ROLE_DISABLED, "{refusal}");
    assert!(tick_records(&root).is_empty(), "no tick ran, so nothing is emitted");
}

// ------------------------------------------------------------------------
// The usage a resumed tick owes (#17552)
// ------------------------------------------------------------------------

/// The roll-resume caller's case, on the fixtures the idle caller's use
/// (`role_runner/tests/usage_owed.rs`).
mod usage_owed {
    use super::*;
    use crate::role_runner::tests::usage_owed as owed;
    use crate::telemetry::trace::SpanName;

    /// A resumed tick, through the real launcher (`ScriptRoleInvocationRunner`
    /// behind a spawn script): its invocation journals the usage it owes
    /// before its root closes, its own close pass pays with the session's one
    /// usage span, and the journal retires with nothing for the next daemon
    /// to mark.
    #[test]
    #[serial]
    fn a_resumed_tick_owes_its_usage_and_its_close_pass_pays() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        enabled(&root, r#""judge""#);
        let _env = owed::stage_backfill_env(tmp.path());
        // Tracing on, pointed at an exporter nothing listens on.
        let _enabled =
            crate::env_test_support::EnvGuard::set(crate::observability::ENABLED_ENV, "true");
        let _endpoint = crate::env_test_support::EnvGuard::set(
            crate::observability::ENDPOINT_ENV,
            "http://127.0.0.1:4318",
        );
        let _exporter =
            crate::env_test_support::EnvGuard::set(crate::observability::EXPORTER_ENV, "otlp");
        let ws = crate::write_scope_test_support::WritableRoot::register(&root);
        let transcript = crate::transcript_tokens::claude_projects_dir()
            .expect("CLAUDE_CONFIG_DIR names the staged projects dir")
            .join(crate::transcript_tokens::project_slug(&root))
            .join(format!("{SID}.jsonl"));
        let script = transcript_spawn_script(&root, &transcript);
        let in_progress = new_in_progress_guard();

        let launched =
            launch(&spec(&root, "judge", &script, &ws.gh), &in_progress, Duration::from_secs(60));

        assert_eq!(settled(launched), RoleResumeState::Succeeded);
        let journal = owed::only_journal(&root);
        assert!(
            owed::owed_before_root_closed(&journal, &owed::closed_root(&journal)),
            "the resumed tick owed its usage before its root closed"
        );
        let (attempt, exported) = owed::closed_then_backfilled(&root);
        let usage = exported.named(&attempt, SpanName::RuntimeUsage);
        assert_eq!(usage.len(), 1, "one usage span for the one model: {usage:?}");
        assert_eq!(usage[0].attributes["loom.tokens.input"], "900");
        assert_eq!(usage[0].attributes["loom.tokens.output"], "120");
        assert!(exported.missing_reasons(&attempt).is_empty());
        assert!(wait_for_condition(20_000, || in_progress.lock().unwrap().is_empty()));
    }
}
