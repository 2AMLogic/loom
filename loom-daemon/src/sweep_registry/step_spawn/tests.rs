//! Step spawn (#11906): the launch, the role's resolvers, the claim
//! contract, the timeout reap and the end-of-step capture.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::capture::{
    emit_step_capture, judge_admission_stop, launch_rejection_of, never_started_reason,
    parse_outcome_line, read_outcome_line, release_class_fallback, release_class_of_line,
    sandbox_unavailable_in, section_outcome, section_release_class, step_exit_evidence,
    step_failure, step_outcome_projection, tick_outcome, unlined_release_class, StepCapture,
    StepEnd, StepOutcomeClass, StepOutcomeLine,
};
use super::ended::{PrRecovery, ProviderRefusal};
use super::lease::{claim_args, claim_verdict, deferred_write_args, pre_claim_args, ClaimRun};
use super::timeout::timed_out;
use super::*;
use crate::observability::ops::capture::capture;
use crate::role_runner::RoleTickOutcome;
use crate::sweep_registry::test_support::{assert_child_wrote, fixture_registry, write_config};
use serial_test::serial;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use tempfile::tempdir;

fn cancel_all(reg: &mut SweepRegistry) {
    let ids: Vec<String> = reg.entries.keys().cloned().collect();
    for id in ids {
        let _ = reg.cancel(&id, Duration::from_millis(50));
    }
}

/// [`cancel_all`] on a shared registry, the lock released before it returns:
/// a later `spawn_step_unlocked` on the same thread must not find it held.
fn cancel_all_shared(registry: &Arc<Mutex<SweepRegistry>>) {
    let mut reg = registry.lock().unwrap();
    cancel_all(&mut reg);
}

fn step_span_reason(spans: &[crate::telemetry::trace::SpanRecord]) -> Vec<(String, String)> {
    spans
        .iter()
        .filter(|s| s.name.as_str() == "loom.dispatch.step")
        .map(|s| {
            (
                s.attributes["loom.dispatch.admission_result"].clone(),
                s.attributes["loom.dispatch.reason"].clone(),
            )
        })
        .collect()
}

// ---- spawn ----------------------------------------------------------------

/// A Judge step launches `/loom:judge N` through the workspace's spawn
/// binary, is tracked as a step holding the PR lock, and emits its span.
#[test]
#[serial]
fn a_step_launches_its_roles_prompt_and_is_tracked_as_a_step() {
    let dir = tempdir().unwrap();
    let (reg, record) = fixture_registry(dir.path());
    let registry = Arc::new(Mutex::new(reg));
    let request = StepSpawnRequest {
        draw_attempt: 2,
        age_source: "events".into(),
        ..StepSpawnRequest::new(9_100, StepRole::Judge)
    };
    let (outcome, signals) = capture(|| SweepRegistry::spawn_step_unlocked(&registry, &request));
    let outcome = outcome.unwrap();
    assert!(outcome.sweep_id.starts_with("step-judge-9100-"), "{}", outcome.sweep_id);
    let recorded = assert_child_wrote(&record, &format!("LOOM_SWEEP_ID={}", outcome.sweep_id));
    assert!(recorded.contains("arg: /loom:judge 9100"), "{recorded}");
    // A PR step's item is a PR, never an issue claim (`build-gate.sh`).
    assert!(recorded.contains("LOOM_SWEEP_CLAIM_OWNED=unset"), "{recorded}");
    let mut reg = registry.lock().unwrap();
    let info = &reg.entries[&outcome.sweep_id];
    assert_eq!(
        info.kind,
        SweepKind::Step {
            item: 9_100,
            role: StepRole::Judge
        }
    );
    assert!(reg.config.locks_dir().join("pr-9100").exists(), "a PR step holds pr-<N>");
    let spans = &signals.spans;
    let span = spans
        .iter()
        .find(|s| s.name.as_str() == "loom.dispatch.step")
        .unwrap();
    assert_eq!(span.attributes["loom.step.draw_attempt"], "2");
    assert_eq!(span.attributes["loom.step.age_source"], "events");
    assert_eq!(step_span_reason(spans), vec![("spawned".into(), "ok".into())]);
    cancel_all(&mut reg);
}

/// Champion's two steps take the flag their targeted mode parses.
#[test]
#[serial]
fn a_champion_merge_step_runs_the_targeted_pr_mode() {
    let dir = tempdir().unwrap();
    let (reg, record) = fixture_registry(dir.path());
    let registry = Arc::new(Mutex::new(reg));
    let outcome = SweepRegistry::spawn_step_unlocked(
        &registry,
        &StepSpawnRequest::new(9_101, StepRole::ChampionMerge),
    )
    .unwrap();
    let recorded = assert_child_wrote(&record, &format!("LOOM_SWEEP_ID={}", outcome.sweep_id));
    assert!(recorded.contains("arg: /loom:champion --pr 9101"), "{recorded}");
    cancel_all_shared(&registry);
}

/// The role's resolvers: `roleModels` / `roleEfforts` for that role, never
/// the sweep's model.
#[test]
#[serial]
fn a_step_runs_with_its_roles_model_and_effort() {
    let dir = tempdir().unwrap();
    let (reg, record) = fixture_registry(dir.path());
    let registry = Arc::new(Mutex::new(reg));
    write_config(
        dir.path(),
        r#"{"autonomous":{"roleRunner":{"roleModels":{"doctor":"claude-doctor-pin"},"roleEfforts":{"doctor":"high"}}}}"#,
    );
    let outcome = SweepRegistry::spawn_step_unlocked(
        &registry,
        &StepSpawnRequest::new(9_102, StepRole::Doctor),
    )
    .unwrap();
    let recorded = assert_child_wrote(&record, &format!("LOOM_SWEEP_ID={}", outcome.sweep_id));
    assert!(recorded.contains("arg: --model\narg: claude-doctor-pin"), "{recorded}");
    assert!(recorded.contains("arg: --effort\narg: high"), "{recorded}");
    let mut reg = registry.lock().unwrap();
    assert_eq!(reg.entries[&outcome.sweep_id].model.as_deref(), Some("claude-doctor-pin"));
    cancel_all(&mut reg);
}

/// An item whose lock another live run holds is refused before any write,
/// and the refusal is a span with its reason.
#[test]
#[serial]
fn a_held_item_is_refused_as_claimed() {
    let dir = tempdir().unwrap();
    let (reg, _) = fixture_registry(dir.path());
    crate::sweep_registry::test_support::write_lock_owner(
        &reg,
        9_103,
        "sweep-issue-9103-1",
        std::process::id(),
    );
    let registry = Arc::new(Mutex::new(reg));
    let (result, signals) = capture(|| {
        SweepRegistry::spawn_step_unlocked(
            &registry,
            &StepSpawnRequest::new(9_103, StepRole::Curator),
        )
    });
    let refusal = result.unwrap_err().downcast::<StepRefusal>().unwrap();
    assert_eq!(refusal.reason, "claimed");
    assert!(registry.lock().unwrap().entries.is_empty());
    assert_eq!(step_span_reason(&signals.spans), vec![("refused".into(), "claimed".into())]);
}

/// A fake `gh` for the Judge spawn gate: `repo view` answers, `pulls/N` is
/// PR 7 at `HEAD` while `pr.json` exists, check runs come from `checks.json`
/// and the combined status is empty. Every call is logged to `calls`.
fn fake_ci_gh(dir: &Path) -> (PathBuf, PathBuf) {
    let calls = dir.join("gh-calls.log");
    let gh = dir.join("fake-gh-ci.sh");
    std::fs::write(
        &gh,
        format!(
            "#!/usr/bin/env bash\necho \"$*\" >> '{calls}'\n\
             if [[ \"$1\" == \"repo\" && \"$2\" == \"view\" ]]; then printf 'acme/widgets\\n'; exit 0; fi\n\
             printf 'HTTP/2 200 OK\\r\\n\\r\\n'\n\
             case \"$*\" in\n\
             *check-runs*) cat '{dir}/checks.json';;\n\
             */status*) if [ -f '{dir}/status.json' ]; then cat '{dir}/status.json'; else printf '%s\\n' '{{\"state\":\"pending\",\"statuses\":[]}}'; fi;;\n\
             *pulls/*) if [ -f '{dir}/pr.json' ]; then cat '{dir}/pr.json'; else exit 1; fi;;\n\
             *rules/branches/*) if [ -f '{dir}/rules.json' ]; then cat '{dir}/rules.json'; else exit 1; fi;;\n\
             *) exit 1;;\n\
             esac\n",
            calls = calls.display(),
            dir = dir.display(),
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&gh).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&gh, perms).unwrap();
    (gh, calls)
}

/// A registry whose Judge spawn asks the fake forge: the role command is
/// installed, and `skip_label_flip` is off so the step has a forge target.
fn judge_spawn_registry(dir: &Path, gh: PathBuf) -> (SweepRegistry, PathBuf) {
    // Launch admission needs a credential pool; callers hold `SharedTokenPool`.
    let (mut reg, record) = fixture_registry(dir);
    // Launch admission (`resolve_step_launch`) runs before the CI gate.
    let defaults = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("defaults");
    for sub in ["roles", "runtimes"] {
        let to = dir.join(".loom").join(sub);
        std::fs::create_dir_all(&to).unwrap();
        for entry in std::fs::read_dir(defaults.join(sub)).unwrap().flatten() {
            if entry.path().extension().and_then(|e| e.to_str()) == Some("json") {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    }
    std::fs::copy(
        dir.join(".loom/scripts/spawn-claude.sh"),
        dir.join(".loom/scripts/spawn-codex.sh"),
    )
    .unwrap();
    let commands = dir.join(".claude/commands/loom");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("judge.md"), "# /loom:judge (test fixture)\n").unwrap();
    std::fs::write(
        dir.join("pr.json"),
        format!(
            r#"{{"number":7,"head":{{"sha":"{HEAD}"}}}}"#,
            HEAD = "0123456789abcdef0123456789abcdef01234567"
        ),
    )
    .unwrap();
    reg.config.gh_bin = Some(gh);
    reg.config.skip_label_flip = false;
    (reg, record)
}

fn set_ci(dir: &Path, status: &str, hours_ago: i64) {
    let started = (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).to_rfc3339();
    std::fs::write(
        dir.join("checks.json"),
        format!(r#"{{"total_count":1,"check_runs":[{{"name":"ci","status":"{status}","started_at":"{started}"}}]}}"#),
    )
    .unwrap();
}

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn set_checks(dir: &Path, checks: serde_json::Value) {
    std::fs::write(dir.join("checks.json"), checks.to_string()).unwrap();
}

fn settled_red_checks() -> serde_json::Value {
    let ago = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let job = "https://github.com/acme/widgets/actions/runs/46261570701/job/141612323651";
    serde_json::json!({"total_count": 2, "check_runs": [
        {"name": "m5a-fast", "status": "completed", "conclusion": "failure", "started_at": ago,
         "html_url": job, "details_url": job},
        {"name": "tools", "status": "in_progress", "started_at": ago}]})
}

fn ci_gate_attrs(spans: &[crate::telemetry::trace::SpanRecord]) -> Vec<(String, String)> {
    let span = spans
        .iter()
        .find(|s| s.name.as_str() == "loom.dispatch.step")
        .expect("one step span");
    let mut attrs: Vec<(String, String)> = span
        .clone()
        .bounded()
        .attributes
        .iter()
        .filter(|(k, _)| k.starts_with("loom.step.ci_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    attrs.sort();
    attrs
}

fn ci_attrs(
    cache_hit: bool,
    settled_red: bool,
    check_runs: usize,
    statuses: usize,
    pending_rows: usize,
) -> Vec<(String, String)> {
    let mut attrs: Vec<(String, String)> = [
        ("loom.step.ci_cache_hit", cache_hit.to_string()),
        ("loom.step.ci_check_runs", check_runs.to_string()),
        ("loom.step.ci_head_sha", HEAD.to_string()),
        ("loom.step.ci_pending_rows", pending_rows.to_string()),
        ("loom.step.ci_settled_red", settled_red.to_string()),
        ("loom.step.ci_state", "young".to_string()),
        ("loom.step.ci_statuses", statuses.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    attrs.sort();
    attrs
}

/// #15972: a Judge head with CI running is refused before any claim or launch.
#[test]
#[serial_test::serial(loom_config_env)]
fn a_judge_step_whose_head_ci_is_running_is_refused_before_any_claim() {
    let dir = tempdir().unwrap();
    let _pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let (gh, calls) = fake_ci_gh(dir.path());
    let (reg, record) = judge_spawn_registry(dir.path(), gh);
    set_ci(dir.path(), "in_progress", 1);
    let registry = Arc::new(Mutex::new(reg));
    let (result, signals) = capture(|| {
        SweepRegistry::spawn_step_unlocked(&registry, &StepSpawnRequest::new(7, StepRole::Judge))
    });
    let refusal = result
        .expect_err("a Judge step whose head's CI is running must not spawn")
        .downcast::<StepRefusal>()
        .unwrap();
    assert_eq!(refusal.reason, CI_PENDING_REASON);
    assert!(registry.lock().unwrap().entries.is_empty());
    assert!(!record.exists(), "nothing launched");
    assert_eq!(step_span_reason(&signals.spans), vec![("refused".into(), "ci_pending".into())]);
    assert_eq!(ci_gate_attrs(&signals.spans), ci_attrs(false, false, 1, 0, 1));
    let log = std::fs::read_to_string(&calls).unwrap();
    assert!(log.contains("check-runs"), "CI was read under the head: {log}");
    assert!(!log.contains("comments"), "no claim ran: {log}");
}

#[test]
#[serial_test::serial(loom_config_env)]
fn an_admitted_young_head_carries_its_reading_past_the_gate() {
    let dir = tempdir().unwrap();
    let _pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let (gh, calls) = fake_ci_gh(dir.path());
    let (reg, record) = judge_spawn_registry(dir.path(), gh);
    set_checks(dir.path(), settled_red_checks());
    std::fs::create_dir_all(reg.config.locks_dir().join("pr-7")).unwrap();
    let registry = Arc::new(Mutex::new(reg));
    let (result, signals) = capture(|| {
        SweepRegistry::spawn_step_unlocked(&registry, &StepSpawnRequest::new(7, StepRole::Judge))
    });
    let refusal = match result {
        Err(e) => e.downcast::<StepRefusal>().unwrap(),
        Ok(_) => panic!("the held PR lock refuses the step past the gate"),
    };
    assert_eq!(refusal.reason, "claimed", "{}", refusal.detail);
    assert_eq!(step_span_reason(&signals.spans), vec![("refused".into(), "claimed".into())]);
    assert_eq!(ci_gate_attrs(&signals.spans), ci_attrs(false, true, 2, 0, 1));
    assert!(!record.exists(), "nothing launched");
    let log = std::fs::read_to_string(&calls).unwrap();
    assert!(log.contains("check-runs"), "CI was read under the head: {log}");
}

#[test]
#[serial]
fn a_spawned_judge_step_span_carries_the_gates_reading() {
    let dir = tempdir().unwrap();
    let (mut reg, record) = fixture_registry(dir.path());
    let reading = crate::pr_planning::CiGateReading {
        head: Some(HEAD.to_string()),
        facts: crate::pr_planning::CiGateFacts {
            state: Some(crate::judge_backstop::CiState::Young),
            settled_red: true,
            check_runs: 2,
            statuses: 0,
            pending_rows: 1,
            cache_hit: false,
            ..crate::pr_planning::CiGateFacts::default()
        },
    };
    let request = StepSpawnRequest::new(9_104, StepRole::Judge);
    let (outcome, signals) = capture(|| {
        let launch = SweepRegistry::resolve_step_launch(&reg.config, &request, None)?;
        let sweep_id = generate_sweep_id(&request.kind());
        reg.acquire_pr_lock(request.item, &sweep_id)?;
        let mut prepared = reg.spawn_prepared_step(&request, &sweep_id, launch, false, None)?;
        prepared.ci_gate = Some(Box::new(reading));
        let (token_name, runtime, death) = prepared.poll();
        reg.finish_step_spawn(prepared, token_name, runtime, death)
    });
    let outcome = outcome.unwrap();
    let recorded = assert_child_wrote(&record, &format!("LOOM_SWEEP_ID={}", outcome.sweep_id));
    assert!(recorded.contains("arg: /loom:judge 9104"), "{recorded}");
    assert_eq!(step_span_reason(&signals.spans), vec![("spawned".into(), "ok".into())]);
    assert_eq!(ci_gate_attrs(&signals.spans), ci_attrs(false, true, 2, 0, 1));
    cancel_all(&mut reg);
}

#[test]
#[serial]
fn a_judge_step_the_gate_never_asked_the_forge_about_reads_unread() {
    let dir = tempdir().unwrap();
    let (reg, _) = fixture_registry(dir.path());
    let registry = Arc::new(Mutex::new(reg));
    let (_, signals) = capture(|| {
        SweepRegistry::spawn_step_unlocked(
            &registry,
            &StepSpawnRequest::new(9_105, StepRole::Judge),
        )
    });
    cancel_all_shared(&registry);
    assert_eq!(
        ci_gate_attrs(&signals.spans),
        vec![
            ("loom.step.ci_cache_hit".to_string(), "false".to_string()),
            ("loom.step.ci_check_runs".to_string(), "0".to_string()),
            ("loom.step.ci_pending_rows".to_string(), "0".to_string()),
            ("loom.step.ci_settled_red".to_string(), "false".to_string()),
            ("loom.step.ci_state".to_string(), "unread".to_string()),
            ("loom.step.ci_statuses".to_string(), "0".to_string()),
        ]
    );
}

#[test]
#[serial_test::serial(loom_config_env)]
fn a_second_ask_within_the_cache_ttl_is_a_hit_with_the_original_reading() {
    let dir = tempdir().unwrap();
    let _pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let (gh, calls) = fake_ci_gh(dir.path());
    let (reg, _) = judge_spawn_registry(dir.path(), gh);
    let ago = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    set_checks(
        dir.path(),
        serde_json::json!({"total_count": 1, "check_runs": [
            {"name": "ci", "status": "completed", "conclusion": "success", "started_at": ago}]}),
    );
    std::fs::write(
        dir.path().join("status.json"),
        serde_json::json!({"state": "pending", "statuses": [
            {"state": "pending", "created_at": ago}, {"state": "success", "created_at": ago}]})
        .to_string(),
    )
    .unwrap();
    let registry = Arc::new(Mutex::new(reg));
    let ask = || {
        capture(|| {
            SweepRegistry::spawn_step_unlocked(
                &registry,
                &StepSpawnRequest::new(7, StepRole::Judge),
            )
        })
        .1
        .spans
    };
    assert_eq!(ci_gate_attrs(&ask()), ci_attrs(false, false, 1, 2, 1));
    assert_eq!(
        ci_gate_attrs(&ask()),
        ci_attrs(true, false, 1, 2, 1),
        "a cache hit carries the original state and counts"
    );
    let log = std::fs::read_to_string(&calls).unwrap();
    assert_eq!(log.matches("check-runs").count(), 1, "CI was read once: {log}");
    assert_eq!(log.matches("/status").count(), 1, "the status was read once: {log}");
}

/// The gate holds only young running CI (#15972, the draw's rule): CI
/// concluded, CI stuck past the 6 h cap, and an unreadable read all answer
/// `None`, so the step spawns as before — and so does a head whose only
/// young pending check runs beside a completed failure a Judge can read
/// mid-run (#15946): its snapshot settles RED and the verdict reads that
/// job's log through the API, so the step spawns instead of waiting the
/// sibling out.
#[test]
#[serial_test::serial(loom_config_env)]
fn the_judge_spawn_gate_fails_open_like_the_draw() {
    let ago = |h: i64| (chrono::Utc::now() - chrono::Duration::hours(h)).to_rfc3339();
    let running = serde_json::json!({"total_count": 1, "check_runs": [{"name": "ci", "status": "in_progress",
        "started_at": ago(1)}]});
    let job = "https://github.com/acme/widgets/actions/runs/46261570701/job/141612323651";
    for (why, checks, pr_page, held, state) in [
        ("CI running at the head", running.clone(), true, true, "young"),
        (
            "CI concluded",
            serde_json::json!({"total_count": 1, "check_runs": [{"name": "ci", "status": "completed",
                "started_at": ago(1)}]}),
            true,
            false,
            "settled",
        ),
        (
            "CI stuck past the cap",
            serde_json::json!({"total_count": 1, "check_runs": [{"name": "ci", "status": "queued",
                "started_at": ago(7)}]}),
            true,
            false,
            "stuck",
        ),
        ("an unreadable read", running, false, false, "unread"),
        (
            "a completed failure beside running CI",
            serde_json::json!({"total_count": 2, "check_runs": [
                {"name": "m5a-fast", "status": "completed", "conclusion": "failure", "started_at": ago(1),
                 "html_url": job, "details_url": job},
                {"name": "tools", "status": "in_progress", "started_at": ago(1)}]}),
            true,
            false,
            "young",
        ),
    ] {
        let dir = tempdir().unwrap();
        let (gh, calls) = fake_ci_gh(dir.path());
        let (reg, _) = judge_spawn_registry(dir.path(), gh.clone());
        std::fs::write(dir.path().join("checks.json"), checks.to_string()).unwrap();
        if !pr_page {
            std::fs::remove_file(dir.path().join("pr.json")).unwrap();
        }
        let target = (gh, dir.path().to_path_buf(), "acme/widgets".to_string());
        let asked = ci_pending_at_spawn(&target, None, 7);
        assert_eq!(asked.pending_head().is_some(), held, "{why}: {asked:?}");
        assert_eq!(asked.head.is_some(), pr_page, "{why}: the head, once resolved, is kept");
        assert_eq!(asked.facts.state_token(), state, "{why}");
        let log = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(log.matches("pulls/7").count(), 1, "{why}: one head read: {log}");
        drop(reg);
    }
}

/// #16721: a head where a context the base branch requires has not
/// registered is what the Judge's `wait-checks` snapshot reads as pending
/// (sky130-ble-baseband PR #301: only CodeQL ran, `sim` never did, and 46
/// Judge steps a day each ended `ci_pending`). The production entrypoint
/// refuses it before any claim while CI on the head is young, and draws it
/// once the context registers, once CI began past the 6 h cap, and when the
/// base's rules cannot be read.
#[test]
#[serial_test::serial(loom_config_env)]
fn a_judge_step_whose_required_context_never_registered_is_refused_then_drawn() {
    let checks = |name: &str, hours: i64| {
        let at = (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();
        format!(
            r#"{{"total_count":1,"check_runs":[{{"name":"{name}","status":"completed","conclusion":"success","started_at":"{at}"}}]}}"#
        )
    };
    let rules = r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"sim"}]}}]"#;
    let setup = |dir: &Path, checks_json: String, with_rules: bool| {
        let (gh, calls) = fake_ci_gh(dir);
        let (reg, record) = judge_spawn_registry(dir, gh.clone());
        std::fs::write(
            dir.join("pr.json"),
            r#"{"number":7,"head":{"sha":"0123456789abcdef0123456789abcdef01234567"},"base":{"ref":"main"}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("checks.json"), checks_json).unwrap();
        if with_rules {
            std::fs::write(dir.join("rules.json"), rules).unwrap();
        }
        (gh, calls, reg, record)
    };

    let dir = tempdir().unwrap();
    let _pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let (_, calls, reg, record) = setup(dir.path(), checks("CodeQL", 1), true);
    let registry = Arc::new(Mutex::new(reg));
    let (result, signals) = capture(|| {
        SweepRegistry::spawn_step_unlocked(&registry, &StepSpawnRequest::new(7, StepRole::Judge))
    });
    let refusal = match result {
        Err(e) => e.downcast::<StepRefusal>().unwrap(),
        Ok(_) => panic!("a head missing a required context must not spawn a Judge"),
    };
    assert_eq!(refusal.reason, CI_PENDING_REASON);
    assert!(registry.lock().unwrap().entries.is_empty());
    assert!(!record.exists(), "nothing launched");
    let log = std::fs::read_to_string(&calls).unwrap();
    assert!(log.contains("rules/branches/main"), "the base's rules were read: {log}");
    assert!(!log.contains("comments"), "no claim ran: {log}");
    assert_eq!(
        ci_gate_attrs(&signals.spans),
        ci_attrs(false, false, 1, 0, 0),
        "young with no pending row: a required context that never registered"
    );

    for (why, checks_json, with_rules) in [
        ("the context registered", checks("sim", 1), true),
        ("CI began past the cap", checks("CodeQL", 7), true),
        ("the rules are unreadable", checks("CodeQL", 1), false),
    ] {
        let dir = tempdir().unwrap();
        let (gh, _, reg, _) = setup(dir.path(), checks_json, with_rules);
        let target = (gh, dir.path().to_path_buf(), "acme/widgets".to_string());
        let asked = ci_pending_at_spawn(&target, None, 7);
        assert_eq!(asked.pending_head(), None, "{why}: drawn");
        assert_eq!(asked.head.as_deref(), Some(HEAD), "{why}: the head is kept");
        assert!(!asked.facts.cache_hit, "{why}: a fresh read");
        drop(reg);
    }
}

/// The refusal's shape: the reason token, and the head abbreviated to 12.
#[test]
fn a_running_ci_refusal_names_its_reason_and_head() {
    let refusal = ci_pending_refusal(7, "0123456789abcdef0123456789abcdef01234567");
    assert_eq!(refusal.reason, "ci_pending");
    assert_eq!(
        refusal.to_string(),
        "step refused (ci_pending): CI is still running at PR #7's head 0123456789ab (#15972); \
         the step is drawn once it concludes"
    );
    assert_eq!(
        ci_pending_refusal(7, "abc").detail,
        "CI is still running at PR #7's head abc (#15972); the step is drawn once it concludes"
    );
}

/// The step child's own environment: its lease file (so its leases are
/// reaped), and the Curator's curation provenance.
#[test]
#[serial]
fn a_step_child_lists_its_leases_and_a_curator_names_its_launch() {
    let root = Path::new("/ws");
    let env = |cmd: &Command, key: &str| {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    };
    let mut cmd = Command::new("true");
    apply_step_env(&mut cmd, root, "step-curator-5-1", StepRole::Curator, Some("opus"), None);
    assert_eq!(
        env(&cmd, crate::pr_lease_reap::LEASE_FILE_ENV),
        Some(
            crate::pr_lease_reap::path_for(root, "step-curator-5-1")
                .display()
                .to_string()
        )
    );
    assert_eq!(
        env(&cmd, crate::host_identity::LEASE_HOST_ID_ENV),
        Some(crate::host_identity::lease_host_identity()),
        "the daemon's lease host id, so a containered session owns its lease"
    );
    assert_eq!(
        env(&cmd, crate::host_identity::HOST_ID_ENV),
        None,
        "the telemetry host id is left alone (#11530)"
    );
    assert_eq!(env(&cmd, "LOOM_CURATION_MODEL").as_deref(), Some("opus"));
    assert_eq!(env(&cmd, "LOOM_CURATION_RUNTIME").as_deref(), Some("unknown"));
    let mut cmd = Command::new("true");
    apply_step_env(&mut cmd, root, "step-judge-5-1", StepRole::Judge, Some("opus"), None);
    assert_eq!(env(&cmd, "LOOM_CURATION_MODEL"), None);
}

/// #16588: a `champion_merge` step child of a queue-mode, broker-routed
/// workspace carries its target's slug — and nothing else about the broker —
/// into its session, so a checkout that cannot see the requirement refuses
/// before any grant. Another role's child, a direct-mode workspace and one
/// that never configured a broker carry none, and a stale inherited value is
/// removed rather than forwarded.
#[test]
#[serial]
fn a_champion_merge_child_carries_its_targets_broker_requirement() {
    use crate::forge_merge_queue::status_route::BROKER_REQUIRED_ENV;
    use crate::workspace_registry::REGISTRY_PATH_ENV;
    let tmp = tempdir().unwrap();
    // No registered workspace: the checkout vouches for itself.
    std::env::set_var(REGISTRY_PATH_ENV, tmp.path().join("absent-workspaces.json"));
    let checkout = |config: &str| {
        let dir = tempdir().unwrap();
        crate::test_git_helpers::run(dir.path(), &["init", "-q"]);
        crate::test_git_helpers::run(
            dir.path(),
            &["remote", "add", "origin", "https://github.com/o/r.git"],
        );
        std::fs::create_dir(dir.path().join(".loom")).unwrap();
        std::fs::write(dir.path().join(".loom/config.json"), config).unwrap();
        dir
    };
    let env = |cmd: &Command, key: &str| {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    };
    let broker = checkout(
        r#"{"champion":{"mergeMode":"queue"},"forge":{"mergeQueue":{"statusCommand":["true"]}}}"#,
    );
    let mut cmd = Command::new("true");
    apply_step_env(
        &mut cmd,
        broker.path(),
        "step-champion_merge-7-1",
        StepRole::ChampionMerge,
        None,
        None,
    );
    assert_eq!(env(&cmd, BROKER_REQUIRED_ENV).as_deref(), Some("o/r"));
    assert_eq!(
        cmd.get_envs()
            .filter(|(k, _)| k.to_string_lossy().contains("mergeQueue"))
            .count(),
        0,
        "the command's argv is never part of the declaration"
    );
    // A stale inherited value never reaches another role's child.
    let mut cmd = Command::new("true");
    cmd.env(BROKER_REQUIRED_ENV, "stale/other");
    apply_step_env(&mut cmd, broker.path(), "step-judge-7-1", StepRole::Judge, None, None);
    assert_eq!(env(&cmd, BROKER_REQUIRED_ENV), None);
    for config in [
        r#"{"champion":{"mergeMode":"direct"},"forge":{"mergeQueue":{"statusCommand":["true"]}}}"#,
        r#"{"champion":{"mergeMode":"queue"}}"#,
    ] {
        let plain = checkout(config);
        let mut cmd = Command::new("true");
        apply_step_env(
            &mut cmd,
            plain.path(),
            "step-champion_merge-7-1",
            StepRole::ChampionMerge,
            None,
            None,
        );
        assert_eq!(env(&cmd, BROKER_REQUIRED_ENV), None, "{config}");
    }
    std::env::remove_var(REGISTRY_PATH_ENV);
}

/// #16588: a `champion_merge` launch whose target requires the host's status
/// broker prepares no private clone — `contain` refuses with the broker
/// obligation — and a walk left with no host-checkout runtime refuses the
/// step `broker_unavailable`, never a generic `runtime_rejected`.
#[test]
fn a_broker_required_champion_merge_launch_refuses_containment_and_types_its_refusal() {
    use crate::forge_merge_queue::status_route::{
        BROKER_UNAVAILABLE_REASON, HOST_BROKER_CONTAINMENT_NOTE,
    };
    use crate::runtime_admission::{RuntimeRejection, RuntimeSource, CONTAINMENT_SATISFIES};
    use crate::runtime_preference::ContainmentPreparer;
    use crate::tokens_pool::private_workspace::{containment::Preparer, JobKind};

    let rejection = RuntimeRejection {
        role: "champion".into(),
        runtime: "codex".into(),
        source: RuntimeSource::Preference,
        unmet_capabilities: vec![CONTAINMENT_SATISFIES.into()],
        reason: "unmet capabilities: worktreeIsolation".into(),
        exhausted_summary_line: None,
    };
    assert!(rejection.containment_eligible());
    let mut preparer = Preparer::new(
        Path::new("/ws"),
        JobKind::Role,
        None,
        "step-champion_merge-x".into(),
        Box::new(|_, _| None),
    );
    preparer.bar_containment(HOST_BROKER_CONTAINMENT_NOTE);
    let refused = preparer
        .contain("champion", None, None, rejection.clone())
        .unwrap_err();
    assert!(
        refused
            .refusal_line()
            .contains(HOST_BROKER_CONTAINMENT_NOTE),
        "{refused}"
    );
    assert_eq!(refused.unmet_capabilities, vec![CONTAINMENT_SATISFIES]);
    assert!(preparer.take().is_none(), "no private clone was prepared");
    assert_eq!(launch_refusal(&refused, Some("o/r"), false).reason, BROKER_UNAVAILABLE_REASON);
    assert_eq!(launch_refusal(&refused, None, false).reason, "runtime_rejected");
    assert_eq!(launch_refusal(&rejection, Some("o/r"), false).reason, "runtime_rejected");
    assert_eq!(launch_refusal(&refused, Some("o/r"), false).detail, refused.refusal_line());

    // #16710: a protected merge is barred and typed the same way, under its
    // own reason, and only for a step that asked for a host checkout.
    use crate::main_ci_watch::placement::{
        HOST_CHECKOUT_CONTAINMENT_NOTE, HOST_CHECKOUT_REQUIRED_REASON,
    };
    preparer.bar_containment(HOST_CHECKOUT_CONTAINMENT_NOTE);
    let protected = preparer
        .contain("champion", None, None, rejection.clone())
        .unwrap_err();
    assert!(preparer.take().is_none(), "no private clone was prepared");
    assert_eq!(launch_refusal(&protected, None, true).reason, HOST_CHECKOUT_REQUIRED_REASON);
    assert_eq!(launch_refusal(&protected, None, false).reason, "runtime_rejected");
    assert_eq!(launch_refusal(&rejection, None, true).reason, "runtime_rejected");
}

#[test]
fn a_pool_or_runtime_gate_refuses_with_its_own_reason() {
    assert_eq!(refusal_of(&RoleTickOutcome::NoTokenPool).reason, "no_token_pool");
    assert_eq!(refusal_of(&RoleTickOutcome::Failure("x".into())).reason, "admission_refused");
}

/// #14026 acceptance criterion 3, at the refusal boundary: a preference-path
/// exhaustion longer than the marker's 160-char cap reaches the step refusal
/// — the text `spawn_step_unlocked` logs after its `sweep_registry:` prefix —
/// as ONE line carrying the full untruncated reason, never the multi-line
/// operator diagnostic.
#[test]
fn a_runtime_rejected_refusal_carries_the_one_line_candidate_rendering() {
    let obligation = "owned account lease plus durable workspace preparation for model \
                      claude/sonnet on profile zai-metered is still outstanding (#13916)";
    let rejection = crate::runtime_admission::RuntimeRejection {
        role: "curator".into(),
        runtime: String::new(),
        source: crate::runtime_admission::RuntimeSource::Preference,
        unmet_capabilities: vec![],
        reason: format!(
            "No runtime in the preference list can serve role \"curator\" right now\n  \
             codex -> not-admitted(unmet capabilities: worktreeIsolation; {obligation})"
        ),
        exhausted_summary_line: Some(
            format!(
                "runtime_rejected role=curator: codex -> not-admitted(unmet capabilities: \
             worktreeIsolation; {obligation})"
            )
            .into_boxed_str(),
        ),
    };
    let refusal = refusal_of(&RoleTickOutcome::RuntimeRejected(rejection));
    assert_eq!(refusal.reason, "runtime_rejected");
    assert!(!refusal.detail.contains('\n'), "one line: {}", refusal.detail);
    assert!(refusal.detail.contains(obligation), "{}", refusal.detail);
    assert!(!refusal.detail.contains('\u{2026}'), "{}", refusal.detail);
    // A rejection without the one-line rendering (the static path) falls back
    // to its own reason, byte-identical to the pre-#14026 refusal text.
    let static_rejection = crate::runtime_admission::RuntimeRejection {
        role: "builder".into(),
        runtime: "codex".into(),
        source: crate::runtime_admission::RuntimeSource::RoleConfig,
        unmet_capabilities: vec!["worktreeIsolation".into()],
        reason: "unmet capabilities: worktreeIsolation".into(),
        exhausted_summary_line: None,
    };
    let refusal = refusal_of(&RoleTickOutcome::RuntimeRejected(static_rejection));
    assert_eq!(refusal.detail, "unmet capabilities: worktreeIsolation");
}

/// #17963: the walk's capability refusal reaches the step as
/// `capability_missing`, one line naming the capability and the runtime, and
/// is never read as a wait for Codex headroom that escalation would report.
#[test]
fn a_capability_refusal_keeps_its_reason_and_is_not_a_codex_wait() {
    use crate::capability::CAPABILITY_MISSING_REASON;
    let rejection = crate::runtime_admission::RuntimeRejection {
        role: "builder".into(),
        runtime: String::new(),
        source: crate::runtime_admission::RuntimeSource::Preference,
        unmet_capabilities: vec![],
        reason: format!("{CAPABILITY_MISSING_REASON}: no runtime on this host can serve"),
        exhausted_summary_line: Some(
            format!("{CAPABILITY_MISSING_REASON} role=builder: codex -> {CAPABILITY_MISSING_REASON}(cloud-profile:x not held by codex (seat))").into_boxed_str(),
        ),
    };
    let refusal = refusal_of(&RoleTickOutcome::RuntimeRejected(rejection.clone()));
    assert_eq!(refusal.reason, CAPABILITY_MISSING_REASON);
    assert!(refusal.detail.starts_with(CAPABILITY_MISSING_REASON), "{}", refusal.detail);
    assert!(!refusal.detail.contains('\n'));
    assert!(!refusal.detail.contains("runtime_rejected"));
    assert_eq!(launch_refusal(&rejection, None, false).reason, CAPABILITY_MISSING_REASON);
    // The escalation pins Codex; a Codex seat that lacks the capability is
    // not headroom to wait for.
    assert!(!crate::step_dispatch::glm_escalation::is_codex_wait_unless_pinned(
        &RoleTickOutcome::RuntimeRejected(rejection),
        false,
    ));
    // An ordinary preference rejection is still the wait.
    let wait = crate::runtime_admission::RuntimeRejection {
        reason: "No runtime in the preference list can serve".into(),
        exhausted_summary_line: None,
        ..crate::runtime_admission::RuntimeRejection {
            role: "builder".into(),
            runtime: String::new(),
            source: crate::runtime_admission::RuntimeSource::Preference,
            unmet_capabilities: vec![],
            reason: String::new(),
            exhausted_summary_line: None,
        }
    };
    assert!(crate::step_dispatch::glm_escalation::is_codex_wait_unless_pinned(
        &RoleTickOutcome::RuntimeRejected(wait),
        false,
    ));
    // A refusal at spawn cools down like a pool gate, never the doubling
    // admission streak, and is this host's constraint on `pick.decision`.
    assert_eq!(
        crate::step_dispatch::step_end::ledger_reason(CAPABILITY_MISSING_REASON),
        Some("pool_gate")
    );
    assert_eq!(
        crate::step_dispatch::tick::disposition_of(CAPABILITY_MISSING_REASON),
        crate::types::QueueDisposition::HostConstraint
    );
}

// ---- B1: the claim --------------------------------------------------------

/// The pre-claim takes the role-keyed lease with the step, under the step's
/// sweep id, and the renewal start is the same claim watching the child.
#[test]
fn the_pre_claim_is_the_role_keyed_lease_with_the_step() {
    let root = Path::new("/ws");
    let args = claim_args(
        root,
        42,
        StepRole::ChampionPromote,
        "step-champion_promote-42-1",
        None,
        Some("codex"),
    );
    // #16709: only a Judge step's lease records the admitted runtime.
    assert_eq!(
        args.join(" "),
        "lease pr claim 42 --role champion --step champion_promote --sweep-id \
         step-champion_promote-42-1 --workspace /ws"
    );
    let renew = claim_args(root, 42, StepRole::Judge, "step-judge-42-1", Some(777), Some("codex"));
    assert!(renew.join(" ").starts_with("lease pr attach 42 "), "renew-only");
    assert!(renew.join(" ").contains("--watch-pid 777"));
    assert!(renew.join(" ").contains("--runtime codex"), "the renewal keeps the runtime");
    let pre = claim_args(root, 42, StepRole::Judge, "step-judge-42-1", None, Some("claude"));
    assert_eq!(
        pre.join(" "),
        "lease pr claim 42 --role judge --step judge --sweep-id step-judge-42-1 --runtime \
         claude --workspace /ws"
    );
}

/// #17576: a step that starts on the captain's grant with its lease comment
/// deferred pre-claims with `--lease-deferred` (every check, no write), and
/// the daemon's writer is the ordinary claim watching the child.
#[test]
fn a_deferred_step_pre_claims_without_writing_and_writes_after_the_spawn() {
    let root = Path::new("/ws");
    let plain = pre_claim_args(root, 42, StepRole::Judge, "step-judge-42-1", Some("codex"), false);
    assert!(!plain.contains(&"--lease-deferred".to_string()), "{plain:?}");
    let pre = pre_claim_args(root, 42, StepRole::Judge, "step-judge-42-1", Some("codex"), true);
    assert_eq!(
        pre.join(" "),
        "lease pr claim 42 --role judge --step judge --sweep-id step-judge-42-1 --runtime \
         codex --workspace /ws --lease-deferred"
    );
    let write =
        deferred_write_args(root, 42, StepRole::Judge, "step-judge-42-1", 777, Some("codex"));
    assert_eq!(
        write.join(" "),
        "lease pr claim 42 --role judge --step judge --sweep-id step-judge-42-1 --runtime \
         codex --workspace /ws --watch-pid 777 --write-deferred"
    );
    // Only the three steps the ruling names may defer (#17576).
    assert!(crate::fleet_dispatch::proto::defers_lease(StepRole::ChampionMerge.as_str()));
    assert!(!crate::fleet_dispatch::proto::defers_lease(StepRole::Builder.as_str()));
}

#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn a_second_review_draws_only_from_runtimes_that_can_review_the_head() {
    use crate::env_test_support::EnvGuard;
    use crate::runtime_preference::role_draw::with_seed;

    let dir = tempdir().unwrap();
    let profile = tempdir().unwrap();
    let _lock = crate::tokens_pool::codex_home_env::lock();
    let _profile = EnvGuard::set("LOOM_CODEX_HOME", profile.path());
    let pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let (gh, calls) = fake_ci_gh(dir.path());
    let (reg, child_record) = judge_spawn_registry(dir.path(), gh);
    write_config(
        dir.path(),
        r#"{"runtimes":{"roleDraw":{"judge":{"1":{"claude/opus":999,"codex":1}}}}}"#,
    );

    let mut request = StepSpawnRequest::new(7, StepRole::Judge);
    request.exclude_runtimes = vec!["claude".into()];
    let resolve = |req: &StepSpawnRequest| {
        with_seed(1, || SweepRegistry::resolve_step_launch(&reg.config, req, None))
    };
    let ordinary = StepSpawnRequest::new(request.item, StepRole::Judge);
    assert_eq!(resolve(&ordinary).unwrap().runtime(), Some("claude"));
    let launch = resolve(&request).unwrap();
    assert_eq!(launch.runtime(), Some("codex"));
    let draw = launch
        .admission
        .admitted
        .unwrap()
        .preference
        .unwrap()
        .draw
        .unwrap();
    assert_eq!(draw.table.len(), 1);
    assert_eq!(draw.table[0].candidate, "codex");

    request.exclude_runtimes.push("codex".into());
    assert_eq!(resolve(&request).err().unwrap().reason, "runtime_excluded");

    // Claude is now eligible but its only account has exhausted its quota.
    request.exclude_runtimes = vec!["codex".into()];
    crate::tokens_pool::bad_tokens::mark_bad_in_dir(pool.path(), "fake", "exhausted").unwrap();
    let registry = Arc::new(Mutex::new(reg));
    let refusal = SweepRegistry::spawn_step_unlocked(&registry, &request)
        .unwrap_err()
        .downcast::<StepRefusal>()
        .unwrap();
    assert_eq!(refusal.reason, "runtime_excluded", "{refusal}");
    assert!(!calls.exists(), "refused before the forge claim");
    assert!(!child_record.exists(), "no Judge session launched");
}

/// #16709: an independent second-review Judge step refuses a launch on a
/// runtime that already approved the head, and one with no admitted runtime.
#[test]
fn a_second_review_refuses_an_excluded_runtime() {
    use crate::runtime_preference::DispatchAdmission;
    let launch = |runtime: Option<&str>| StepLaunch {
        command: Default::default(),
        admission: DispatchAdmission {
            admitted: runtime.map(|r| crate::runtime_admission::ResolvedRuntime {
                role: "judge".into(),
                runtime: r.into(),
                source: crate::runtime_admission::RuntimeSource::Preference,
                adapter: std::path::PathBuf::from("/adapter"),
                role_manifest: std::path::PathBuf::from("/role.json"),
                runtime_manifest: std::path::PathBuf::from("/runtime.json"),
                suggested_worker_type: None,
                preference: None,
                execution: None,
            }),
            ..DispatchAdmission::none()
        },
        model: None,
        effort: None,
        model_configured: None,
        model_fallback: None,
        profile_model: None,
        selection: None,
        escalation: None,
    };
    let mut req = StepSpawnRequest::new(7, StepRole::Judge);
    assert!(super::excluded_runtime_refusal(&req, &launch(Some("claude"))).is_none());
    req.exclude_runtimes = vec!["claude".into()];
    let r = super::excluded_runtime_refusal(&req, &launch(Some("claude"))).unwrap();
    assert_eq!(r.reason, "runtime_excluded");
    assert!(super::excluded_runtime_refusal(&req, &launch(Some("codex"))).is_none());
    assert!(super::excluded_runtime_refusal(&req, &launch(None)).is_some());
}

#[test]
fn a_lost_or_unreadable_pre_claim_refuses_the_step() {
    assert_eq!(claim_verdict(&ClaimRun::Exited(0)), Ok(()));
    let reason = |run: ClaimRun| claim_verdict(&run).unwrap_err().reason;
    assert_eq!(reason(ClaimRun::Exited(4)), "claim_lost");
    assert_eq!(reason(ClaimRun::Exited(6)), "backstop_hold");
    // #12105: a Doctor that found another actor active on the PR.
    assert_eq!(reason(ClaimRun::Exited(7)), "peer_active");
    assert_eq!(reason(ClaimRun::Exited(5)), "claim_unverified");
    assert_eq!(reason(ClaimRun::TimedOut), "claim_unverified");
    assert_eq!(reason(ClaimRun::SpawnFailed), "claim_unverified");
    assert_eq!(reason(ClaimRun::Signaled), "claim_unverified");
}

// ---- B3: the timeout ------------------------------------------------------

#[test]
#[serial]
fn each_role_has_its_timeout_and_builder_the_sweeps() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let role_timeout = crate::role_runner::DEFAULT_ROLE_TIMEOUT;
    assert_eq!(step_timeout(root, StepRole::Judge), role_timeout);
    assert_eq!(step_timeout(root, StepRole::Curator), role_timeout);
    std::env::remove_var(super::super::watchdog::STALE_SWEEP_AGE_ENV);
    assert!(step_timeout(root, StepRole::Builder) > role_timeout);
    std::env::set_var(super::super::watchdog::STALE_SWEEP_AGE_ENV, "7200");
    assert_eq!(step_timeout(root, StepRole::Builder), Duration::from_secs(7200));
    std::env::remove_var(super::super::watchdog::STALE_SWEEP_AGE_ENV);
    let now = Utc::now();
    let secs = role_timeout.as_secs() as i64;
    assert!(!timed_out(role_timeout, now - chrono::Duration::seconds(secs - 5), now));
    assert!(timed_out(role_timeout, now - chrono::Duration::seconds(secs + 5), now));
}

/// A fake `gh` answering the issue read with `labels` on an open item, and
/// recording every call.
fn fake_gh(dir: &Path, labels: &str) -> (PathBuf, PathBuf) {
    let fake = dir.join("fake-gh.sh");
    let log = dir.join("gh-calls.log");
    let script = format!(
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> "{log}"
if [ "$1" = "api" ]; then
  case "$*" in
    *".pull_request != null"*) echo "true" ;;
    *".state"*) printf '{{"body":"","state":"open","closed_at":null,"labels":[{labels}]}}' ;;
    *) echo "[]" ;;
  esac
fi
exit 0
"#,
        log = log.display(),
    );
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    (fake, log)
}

/// B3: a Judge step past its timeout is killed, and its claim is released
/// back to `loom:review-requested` through the step restore; a step still
/// inside its timeout is left alone.
#[test]
#[serial]
fn a_step_past_its_timeout_is_reaped_and_its_claim_restored() {
    let dir = tempdir().unwrap();
    let (gh, calls) = fake_gh(dir.path(), "\"loom:reviewing\"");
    let mut config = SweepRegistryConfig::new(dir.path().to_path_buf());
    config.gh_bin = Some(gh);
    config.skip_label_flip = false;
    config.journal_path = Some(dir.path().join("journal.json"));
    config.outcomes_journal_path = Some(dir.path().join("outcomes.jsonl"));
    config.outcome_telemetry_path = Some(dir.path().join("telemetry.jsonl"));
    let mut reg = SweepRegistry::new(config);

    let insert = |reg: &mut SweepRegistry, item: u32, age: Duration| {
        let child = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let id = format!("step-judge-{item}-1");
        let lock = reg.config.locks_dir().join(format!("pr-{item}"));
        std::fs::create_dir_all(&lock).unwrap();
        let owner = LockOwner::new(item, pid, id.as_str());
        std::fs::write(lock.join("owner.json"), serde_json::to_string(&owner).unwrap()).unwrap();
        reg.children.insert(id.clone(), child);
        reg.entries.insert(
            id.clone(),
            SweepInfo {
                pgid: Some(pid),
                runtime: "claude".into(),
                started_at: Utc::now() - chrono::Duration::from_std(age).unwrap(),
                ..SweepInfo::test_fixture(
                    id.clone(),
                    SweepKind::Step {
                        item,
                        role: StepRole::Judge,
                    },
                    pid,
                    reg.compute_step_log_path(item, StepRole::Judge),
                )
            },
        );
        (id, pid)
    };
    let past = step_timeout(dir.path(), StepRole::Judge) + Duration::from_secs(60);
    let (late, late_pid) = insert(&mut reg, 9_200, past);
    let (fresh, fresh_pid) = insert(&mut reg, 9_201, Duration::from_secs(60));

    assert_eq!(reg.reap_step_timeouts(), 1);
    assert!(reg.entries[&late].state.is_terminal(), "{:?}", reg.entries[&late].state);
    assert!(
        crate::sweep_registry::test_support::wait_until_dead(late_pid, 10_000),
        "the timed-out step is killed"
    );
    assert!(!reg.config.locks_dir().join("pr-9200").exists(), "its lock is released");
    let gh_calls = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(
        gh_calls.contains(
            "pr edit 9200 --remove-label loom:reviewing --add-label loom:review-requested"
        ),
        "the claim is restored: {gh_calls}"
    );
    assert!(matches!(reg.entries[&fresh].state, SweepState::Running));
    assert!(!gh_calls.contains("9201"), "a step inside its timeout is untouched");
    assert!(!super::timeout::take_timed_out(&late), "the timeout mark was consumed");
    let _ = reg.cancel(&fresh, Duration::from_millis(50));
    let _ = crate::sweep_registry::test_support::wait_until_dead(fresh_pid, 10_000);
}

// ---- the end: outcome line and capture ------------------------------------

#[test]
fn an_outcome_line_parses_and_the_prompts_template_does_not() {
    let line = parse_outcome_line(
        "done. LOOM_STEP_OUTCOME role=judge target=42 class=verdict reason=approved",
    )
    .unwrap();
    assert_eq!(line.role, "judge");
    assert_eq!(line.target, 42);
    assert_eq!(line.class, StepOutcomeClass::Verdict);
    assert_eq!(line.reason, "approved");
    assert!(parse_outcome_line(
        "`LOOM_STEP_OUTCOME role=judge target=<n> class=<verdict|noop|refused|failed> reason=<token>`"
    )
    .is_none());
}

/// #14168: the three framings runtimes put on the line — bare, backticked,
/// inside a JSON text event (the wrapper's `"}` or literal `\n` escape
/// glued to the last token) — parse to the identical `StepOutcomeLine`.
#[test]
fn the_three_outcome_line_framings_parse_identically() {
    let expected = StepOutcomeLine {
        role: "judge".into(),
        target: 7,
        class: StepOutcomeClass::Verdict,
        reason: "ci_pending".into(),
    };
    let bare = "LOOM_STEP_OUTCOME role=judge target=7 class=verdict reason=ci-pending";
    let backticked = "`LOOM_STEP_OUTCOME role=judge target=7 class=`verdict` reason=`ci-pending`";
    let json_event = concat!(
        r#"{"type":"text","text":"LOOM_STEP_OUTCOME role=judge target=7 "#,
        r#"class=verdict reason=ci-pending\n"}"#,
    );
    for (framing, raw) in [
        ("bare", bare),
        ("backticked", backticked),
        ("json-text-event", json_event),
    ] {
        assert_eq!(parse_outcome_line(raw).unwrap(), expected, "{framing}");
    }
    // A quoted value inside the JSON framing ends at its closing quote, and
    // the JSON keys around it never read as outcome fields.
    let quoted = r#"{"role":"assistant","text":"LOOM_STEP_OUTCOME role=judge target=7 class=verdict reason=ci-pending"}"#;
    assert_eq!(parse_outcome_line(quoted).unwrap(), expected);
}

/// #14168: a recorded `reason` is the reason as written (its `-` folded),
/// truncated to a fixed bound so a runaway line cannot pin an unbounded
/// attribute value.
#[test]
fn a_reason_is_recorded_bounded() {
    let long = "r".repeat(500);
    let line = parse_outcome_line(&format!(
        "LOOM_STEP_OUTCOME role=judge target=1 class=noop reason={long}"
    ))
    .unwrap();
    assert_eq!(line.reason.chars().count(), 64);
    assert!(line.reason.chars().all(|c| c == 'r'));
    let short =
        parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=1 class=noop reason=ci-pending")
            .unwrap();
    assert_eq!(short.reason, "ci_pending", "as written, folded");
}

/// #14168: an unknown class is not a parseable line, so the step records
/// `none` — the countable no-outcome value — on the span and the record.
#[test]
fn an_unknown_class_yields_none() {
    assert!(
        parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=1 class=banana reason=x").is_none()
    );
    assert_eq!(step_outcome_projection(None), ("none".to_string(), String::new()));
    assert_eq!(
        step_outcome_projection(Some(
            &parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=1 class=noop reason=x")
                .unwrap()
        )),
        ("noop".to_string(), "x".to_string())
    );
}

/// #12541: a Champion step writes only its `CHAMPION-STEP` line, so the
/// captain release takes that line's class, not `failed`.
#[test]
fn a_champion_steps_release_class_is_its_champion_line_folded() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("step.log");
    let header = |id: &str| {
        format!("==== loom-daemon dispatch: t sweep_id={id} item=7 step=champion_merge ====\n")
    };
    let role = StepRole::ChampionMerge;
    for (outcome, class) in [
        ("triaged", "verdict"),
        ("merged", "verdict"),
        ("not-eligible", "refused"),
        ("held", "noop"),
        ("requeued", "ci_wait"),
        ("failed", "failed"),
    ] {
        let body = format!("{}CHAMPION-STEP mode=pr item=7 outcome={outcome}\n", header("s-1"));
        std::fs::write(&log, body).unwrap();
        assert_eq!(release_class_fallback(&log, "s-1", role, 7), class, "{outcome}");
    }
    // #16588: the typed placement stop releases as its own neutral outcome,
    // never the `ci_wait` a bare `requeued` reads as nor a ladder-climbing
    // `noop`.
    for outcome in ["requeued", "skipped"] {
        let body = format!(
            "{}CHAMPION-STEP mode=pr item=7 outcome={outcome} reason=broker_unavailable\n",
            header("s-1")
        );
        std::fs::write(&log, body).unwrap();
        assert_eq!(
            release_class_fallback(&log, "s-1", role, 7),
            crate::fleet_dispatch::table::BROKER_UNAVAILABLE_OUTCOME,
            "{outcome}"
        );
    }
    // #16710: so does a protected merge met in a private seat.
    for outcome in ["requeued", "skipped"] {
        let body = format!(
            "{}CHAMPION-STEP mode=pr item=7 outcome={outcome} reason=host_checkout_required\n",
            header("s-1")
        );
        std::fs::write(&log, body).unwrap();
        assert_eq!(
            release_class_fallback(&log, "s-1", role, 7),
            crate::fleet_dispatch::table::HOST_CHECKOUT_REQUIRED_OUTCOME,
            "{outcome}"
        );
    }
    // Another item's line, an earlier run's line, or no line: `failed`.
    let other = format!("{}CHAMPION-STEP mode=pr item=8 outcome=merged\n", header("s-1"));
    std::fs::write(&log, other).unwrap();
    assert_eq!(release_class_fallback(&log, "s-1", role, 7), "failed");
    let earlier = format!(
        "{}CHAMPION-STEP mode=pr item=7 outcome=merged\n{}",
        header("s-1"),
        header("s-2")
    );
    std::fs::write(&log, earlier).unwrap();
    assert_eq!(release_class_fallback(&log, "s-2", role, 7), "failed");
    assert_eq!(release_class_fallback(&dir.path().join("none.log"), "s-1", role, 7), "failed");
}

/// #16720: the section outcome the release and the span close share. A
/// stop's gate is bounded; a non-stop, a placement stop and every
/// unreadable shape carry none, and a missing line is `None`, never a
/// fabricated `failed`.
#[test]
fn a_champion_section_outcome_carries_its_bounded_gate() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("step.log");
    let header = "==== loom-daemon dispatch: t sweep_id=s-1 item=7 step=champion_merge ====\n";
    let read = |body: &str| {
        std::fs::write(&log, format!("{header}{body}")).unwrap();
        section_outcome(&log, "s-1", StepRole::ChampionMerge, 7)
            .map(|o| (o.class.as_str(), o.reason, o.champion_gate))
    };
    let some = |class, reason: &str, gate: Option<&str>| {
        Some((class, reason.to_string(), gate.map(str::to_string)))
    };
    assert_eq!(
        read("CHAMPION-STEP mode=pr item=7 outcome=merged\n"),
        some("verdict", "merged", None)
    );
    assert_eq!(
        read("CHAMPION-STEP mode=pr item=7 outcome=requeued reason=merge_rc7\n"),
        some("noop", "requeued", Some("merge_rc7"))
    );
    assert_eq!(
        read("CHAMPION-STEP mode=pr item=7 outcome=skipped reason=ci_pending\n"),
        some("noop", "skipped", Some("ci_pending"))
    );
    // Free text from the line never reaches the gate.
    assert_eq!(
        read("CHAMPION-STEP mode=pr item=7 outcome=skipped reason=whatever_you_like\n"),
        some("noop", "skipped", Some("unspecified"))
    );
    assert_eq!(
        read("CHAMPION-STEP mode=pr item=7 outcome=requeued\n"),
        some("noop", "requeued", Some("unspecified"))
    );
    // The placement stop's reason already is its gate.
    assert_eq!(
        read("CHAMPION-STEP mode=pr item=7 outcome=skipped reason=broker_unavailable\n"),
        some("noop", "broker_unavailable", None)
    );
    // A runtime's JSON text event wraps the line; the prefix is still found.
    assert_eq!(
        read("{\"type\":\"text\",\"text\":\"CHAMPION-STEP mode=pr item=7 outcome=held\"}\n"),
        some("noop", "held", None)
    );
    for not_this_step in [
        "CHAMPION-STEP mode=pr item=8 outcome=merged\n",
        "CHAMPION-STEP mode=issue item=7 outcome=promoted\n",
        "CHAMPION-STEP mode=pr item=7 outcome=banana\n",
        "",
    ] {
        assert_eq!(read(not_this_step), None, "{not_this_step:?}");
        assert_eq!(section_release_class(None), "failed");
    }
    // A headerless log has no section of this sweep.
    std::fs::write(&log, "CHAMPION-STEP mode=pr item=7 outcome=merged\n").unwrap();
    assert_eq!(section_outcome(&log, "s-1", StepRole::ChampionMerge, 7), None);
    // An issue-mode Champion step reads its own mode.
    std::fs::write(
        &log,
        "==== loom-daemon dispatch: t sweep_id=s-1 item=8 step=champion_promote ====\n\
         CHAMPION-STEP mode=issue item=8 outcome=promoted\n",
    )
    .unwrap();
    let promoted = section_outcome(&log, "s-1", StepRole::ChampionPromote, 8).unwrap();
    assert_eq!(
        (promoted.class.as_str(), promoted.reason.as_str(), promoted.champion_gate),
        ("verdict", "promoted", None)
    );
}

/// #14874: the release fallback reads only the requested dispatch's own
/// section. A `requeued` line of a later dispatch is not this step's
/// `ci_wait`; a requested section that wrote no line releases `failed`, and
/// so does a sweep the log's headers do not name.
#[test]
fn the_release_fallback_reads_only_the_requested_dispatchs_section() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("step.log");
    let header = |id: &str| {
        format!("==== loom-daemon dispatch: t sweep_id={id} item=7 step=champion_merge ====\n")
    };
    let role = StepRole::ChampionMerge;
    std::fs::write(
        &log,
        format!(
            "{}CHAMPION-STEP mode=pr item=7 outcome=merged\n\
             {}CHAMPION-STEP mode=pr item=7 outcome=requeued\n",
            header("c-7-1"),
            header("c-7-2"),
        ),
    )
    .unwrap();
    assert_eq!(release_class_fallback(&log, "c-7-1", role, 7), "verdict");
    assert_eq!(release_class_fallback(&log, "c-7-2", role, 7), "ci_wait");
    // The `requeued` line only in the later dispatch, the requested section
    // empty: not this step's `ci_wait` — `failed`, the no-line release.
    std::fs::write(
        &log,
        format!(
            "{}{}CHAMPION-STEP mode=pr item=7 outcome=requeued\n",
            header("c-7-1"),
            header("c-7-2"),
        ),
    )
    .unwrap();
    assert_eq!(release_class_fallback(&log, "c-7-1", role, 7), "failed");
    assert_eq!(release_class_fallback(&log, "c-7-3", role, 7), "failed");
}

/// #15818: a Builder step that concluded with its `.no-changes-needed`
/// marker alone wrote no line. The captain is told `noop`, so however fast
/// the pass was it is never a `fast_fail` on the fleet-wide streak (#13919);
/// every other lineless step releases what its log gives.
#[test]
fn a_marker_only_builder_releases_noop_to_the_captain() {
    assert_eq!(unlined_release_class(true, "failed"), "noop");
    assert_eq!(unlined_release_class(false, "failed"), "failed");
    assert_eq!(unlined_release_class(false, "ci_wait"), "ci_wait");
    let fast = std::time::Duration::from_secs(40);
    let captain =
        |class| super::capture::fast_fail_release_class(StepRole::Builder, class, None, fast, 60);
    assert_eq!(captain(unlined_release_class(true, "failed")), "noop");
    assert_eq!(
        captain(unlined_release_class(false, "failed")),
        crate::fleet_dispatch::table::FAST_FAIL_OUTCOME
    );
}

/// #14874 + #14168: a bare, backticked and JSON-framed current-dispatch
/// outcome line all reach trace capture with the same class and reason.
#[test]
fn wrapped_outcome_lines_read_through_capture() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("step.log");
    let header = "==== loom-daemon dispatch: t sweep_id=j-2-1 item=2 step=judge ====\n";
    for line in [
        "LOOM_STEP_OUTCOME role=judge target=2 class=noop reason=ci-pending",
        "`LOOM_STEP_OUTCOME role=judge target=2 class=noop reason=ci_pending`",
        "{\"type\":\"text\",\"text\":\"LOOM_STEP_OUTCOME role=judge target=2 class=noop \
         reason=ci_pending\\n\"}",
    ] {
        std::fs::write(&log, format!("{header}{line}\n")).unwrap();
        let read = read_outcome_line(&log, "j-2-1", StepRole::Judge, 2)
            .unwrap_or_else(|| panic!("no line read: {line}"));
        assert_eq!(read.class, StepOutcomeClass::Noop, "{line}");
        assert_eq!(read.reason, "ci_pending", "{line}");
    }
}

#[test]
fn the_outcome_line_is_read_after_this_steps_own_header_only() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("step.log");
    std::fs::write(
        &log,
        "==== loom-daemon dispatch: t sweep_id=step-judge-4-1 item=4 step=judge ====\n\
         LOOM_STEP_OUTCOME role=judge target=4 class=failed reason=crash\n\
         ==== loom-daemon dispatch: t sweep_id=step-judge-4-2 item=4 step=judge ====\n\
         LOOM_STEP_OUTCOME role=judge target=4 class=noop reason=already_judged\n",
    )
    .unwrap();
    let read = |id: &str| read_outcome_line(&log, id, StepRole::Judge, 4);
    assert_eq!(read("step-judge-4-2").unwrap().class, StepOutcomeClass::Noop);
    // #14874: the earlier run's own dispatch section bounds its read — a
    // later dispatch's result for the same item is not its (this was the
    // defect: the earlier sweep read the later `noop`).
    assert_eq!(read("step-judge-4-1").unwrap().class, StepOutcomeClass::Failed);
    assert!(read("step-judge-4-3").is_none());
}

/// #14874: trace capture takes only its own dispatch's section — bounded by
/// the next dispatch header, its `sweep_id` matched as a complete field (an
/// id that is a prefix of another's is not a match), never a transcript
/// mention of one — and within it the last line naming this step's role and
/// item.
#[test]
fn trace_capture_reads_only_its_own_dispatch_and_target() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("step.log");
    std::fs::write(
        &log,
        "==== loom-daemon dispatch: t sweep_id=judge-9-1 item=9 step=judge ====\n\
         LOOM_STEP_OUTCOME role=judge target=9 class=failed reason=crash\n\
         ==== loom-daemon dispatch: t sweep_id=judge-9-2 item=9 step=judge ====\n\
         the transcript mentions sweep_id=judge-9-2 scheduling a rerun\n\
         LOOM_STEP_OUTCOME role=curator target=9 class=verdict reason=curated\n\
         LOOM_STEP_OUTCOME role=judge target=8 class=verdict reason=reviewed\n\
         LOOM_STEP_OUTCOME role=judge target=9 class=refused reason=claimed\n\
         ==== loom-daemon dispatch: t sweep_id=judge-9-21 item=9 step=judge ====\n\
         LOOM_STEP_OUTCOME role=judge target=9 class=noop reason=already_judged\n",
    )
    .unwrap();
    // The requested section's own last matching line: the mention of
    // `sweep_id=judge-9-2` in the transcript is not a header, the lines for
    // another role or target are not this step's, and the later dispatch's
    // `noop` is beyond the section bound.
    let line = read_outcome_line(&log, "judge-9-2", StepRole::Judge, 9).unwrap();
    assert_eq!((line.class.as_str(), line.reason.as_str()), ("refused", "claimed"));
    // `judge-9-2` is a prefix of `judge-9-21`: each reads its own section.
    let later = read_outcome_line(&log, "judge-9-21", StepRole::Judge, 9).unwrap();
    assert_eq!(later.reason, "already_judged");
    assert!(read_outcome_line(&log, "judge-9-3", StepRole::Judge, 9).is_none());
}

#[test]
fn a_launch_rejection_is_spent_only_on_a_genuine_exit_78_without_a_line() {
    let reported = Some("preflight_role_admission");
    let end = StepEnd::Exited(Some(78));
    assert_eq!(launch_rejection_of(end, None, reported), reported);
    let line =
        parse_outcome_line("LOOM_STEP_OUTCOME role=builder target=2 class=failed reason=no_pr");
    assert_eq!(launch_rejection_of(end, line.as_ref(), reported), None);
    assert_eq!(launch_rejection_of(end, None, None), None);
    for other in [
        StepEnd::TimedOut,
        StepEnd::Cancelled,
        StepEnd::Exited(None),
        StepEnd::Exited(Some(1)),
    ] {
        assert_eq!(launch_rejection_of(other, None, reported), None);
    }
}

/// #14951: each way a Judge step ends without ever reaching the model reaps
/// with a reason that writes no no-verdict record; a Judge that ran and ended
/// without a verdict still records (`exited`, `timeout`). #16163: a step
/// whose seat's sandbox refused every tool call is one of them — it exited 0
/// having reviewed nothing, which the captain release (#14506) and the ledger
/// (#14455) already charge the item nothing for. #16599: so does a step its
/// provider ended on a rate limit, before any model step or after one — the
/// run died on the provider, not on the PR — reaping under its own token.
#[test]
fn a_judge_step_that_never_started_writes_no_no_verdict_record() {
    use crate::cli::pr_lease::backstop::reaped_release_fields;
    use crate::cli::pr_lease::Role;
    use crate::pr_lease_reap::{
        REASON_ALREADY_JUDGED, REASON_CLAIMED, REASON_LAUNCH_REJECTED, REASON_PROBE_FAILED,
        REASON_PROVIDER_EXHAUSTED, REASON_RATE_LIMITED, REASON_SANDBOX_UNAVAILABLE,
        REASON_SPAWN_FAILED, REASON_TIMEOUT,
    };
    use crate::step_dispatch::outcome_ledger::{self, SANDBOX_UNAVAILABLE};
    use std::time::Duration;

    let window = Duration::from_secs(120);
    let fast = Duration::from_secs(1);
    let slow = Duration::from_secs(900);
    let exit78 = StepEnd::Exited(Some(78));
    let line = parse_outcome_line(
        "LOOM_STEP_OUTCOME role=judge target=7 class=noop reason=already_judged",
    );
    // The line `end_step` synthesizes for a sandbox refusal.
    let refused = parse_outcome_line(&format!(
        "LOOM_STEP_OUTCOME role=judge target=7 class=failed reason={SANDBOX_UNAVAILABLE}"
    ));
    // #17488: the line a Judge writes when a gate before its claim failed.
    let probe = parse_outcome_line(
        "LOOM_STEP_OUTCOME role=judge target=7 class=failed reason=probe_failed",
    );

    // The reap reason `end_step` picks, as it picks it.
    let reason = |end, line, typed, refusal, sandbox, ran_for| {
        never_started_reason(end, line, typed, refusal, sandbox, ran_for, window)
            .or(judge_admission_stop(StepRole::Judge, end, line))
            .unwrap_or(match end {
                StepEnd::TimedOut => REASON_TIMEOUT,
                StepEnd::Cancelled => "cancelled",
                StepEnd::Exited(_) => "exited",
            })
    };
    let state = || {
        Some((
            true,
            "3".repeat(40),
            vec![
                "loom:review-requested".to_string(),
                "loom:reviewing".to_string(),
            ],
        ))
    };
    let recorded = |reason: &str| {
        !reaped_release_fields(Role::Judge, state(), reason, None, |_| {
            panic!("an ordinary review owes no second review")
        })
        .is_empty()
    };

    // #17488: a Judge whose own line says a gate before the claim could not
    // answer never reached the review, however long the session ran; the
    // same line from another role, or another failure from a Judge, ran.
    assert_eq!(
        reason(StepEnd::Exited(Some(0)), probe.as_ref(), false, None, false, slow),
        REASON_PROBE_FAILED
    );
    assert_eq!(REASON_PROBE_FAILED, outcome_ledger::PROBE_FAILED);
    assert_eq!(judge_admission_stop(StepRole::Builder, exit78, probe.as_ref()), None);
    // The protected-review eligibility probe can also decline normally.
    // The Judge exits before its own claim, so there was no review.
    assert_eq!(
        reason(StepEnd::Exited(Some(0)), line.as_ref(), false, None, false, slow),
        REASON_ALREADY_JUDGED
    );
    assert_eq!(judge_admission_stop(StepRole::Doctor, exit78, line.as_ref()), None);
    assert_eq!(
        reason(StepEnd::TimedOut, line.as_ref(), false, None, false, slow),
        REASON_TIMEOUT
    );
    assert_eq!(reason(StepEnd::Cancelled, line.as_ref(), false, None, false, fast), "cancelled");
    let claimed =
        parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=7 class=refused reason=claimed");
    assert_eq!(
        reason(StepEnd::Exited(Some(0)), claimed.as_ref(), false, None, false, slow),
        REASON_CLAIMED
    );
    assert_eq!(judge_admission_stop(StepRole::Doctor, exit78, claimed.as_ref()), None);
    assert_eq!(
        reason(StepEnd::TimedOut, claimed.as_ref(), false, None, false, slow),
        REASON_TIMEOUT
    );
    for refusal in ["closed", "frozen", "target_is_issue"] {
        let line = parse_outcome_line(&format!(
            "LOOM_STEP_OUTCOME role=judge target=7 class=refused reason={refusal}"
        ));
        let reaped =
            judge_admission_stop(StepRole::Judge, StepEnd::Exited(Some(0)), line.as_ref()).unwrap();
        assert_eq!(reaped, refusal);
        assert!(!recorded(reaped));
    }
    // Losing the claim at verdict time can follow a completed review.
    let lost =
        parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=7 class=refused reason=claim_lost");
    assert_eq!(judge_admission_stop(StepRole::Judge, exit78, lost.as_ref()), None);
    let crashed =
        parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=7 class=failed reason=crashed");
    assert_eq!(
        reason(StepEnd::Exited(Some(1)), crashed.as_ref(), false, None, false, fast),
        "exited"
    );

    // A typed rejection (exit 78 + the launcher's report), however long it took.
    assert_eq!(reason(exit78, None, true, None, false, slow), REASON_LAUNCH_REJECTED);
    // Codex hook trust / empty Claude pool: a spawn script's own `exit 78`,
    // untyped, inside the window (the incident's sub-second exits).
    assert_eq!(reason(exit78, None, false, None, false, fast), REASON_LAUNCH_REJECTED);
    // A provider-exhausted run, whatever its exit.
    assert_eq!(
        reason(
            StepEnd::Exited(Some(1)),
            None,
            false,
            Some(ProviderRefusal::Exhausted),
            false,
            slow
        ),
        REASON_PROVIDER_EXHAUSTED
    );
    // Typed rejection wins over exhaustion.
    assert_eq!(
        reason(exit78, None, true, Some(ProviderRefusal::Exhausted), false, fast),
        REASON_LAUNCH_REJECTED
    );
    // #16163: a sandbox refusal, exit 0 with the synthesized line. The token
    // is the ledger's, and its reap records nothing.
    assert_eq!(
        reason(StepEnd::Exited(Some(0)), refused.as_ref(), false, None, true, fast),
        REASON_SANDBOX_UNAVAILABLE
    );
    assert_eq!(REASON_SANDBOX_UNAVAILABLE, SANDBOX_UNAVAILABLE);
    // A typed rejection or an exhausted seat still wins over the sandbox.
    assert_eq!(reason(exit78, None, true, None, true, slow), REASON_LAUNCH_REJECTED);
    assert_eq!(reason(exit78, None, false, None, true, fast), REASON_LAUNCH_REJECTED);
    assert_eq!(
        reason(
            StepEnd::Exited(Some(1)),
            None,
            false,
            Some(ProviderRefusal::Exhausted),
            true,
            slow
        ),
        REASON_PROVIDER_EXHAUSTED
    );
    // #16599: a launch that ended on a rate limit the harness never recovered
    // from — before any model step, or after one that made edits — reaps as
    // `rate_limited`, its own token (never `launch_rejected`: the step may
    // well have started work), and records nothing either: the provider, not
    // the PR, ended the run. It ranks exactly like an exhausted seat.
    use ProviderRefusal::RateLimited;
    assert_eq!(
        reason(StepEnd::Exited(Some(1)), None, false, Some(RateLimited), false, fast),
        REASON_RATE_LIMITED
    );
    assert_eq!(
        reason(StepEnd::Exited(Some(1)), None, false, Some(RateLimited), false, slow),
        REASON_RATE_LIMITED
    );
    assert_eq!(REASON_RATE_LIMITED, outcome_ledger::RATE_LIMITED);
    assert_eq!(
        reason(exit78, None, true, Some(RateLimited), false, fast),
        REASON_LAUNCH_REJECTED
    );
    assert_eq!(
        reason(StepEnd::Exited(Some(1)), None, false, Some(RateLimited), true, slow),
        REASON_RATE_LIMITED
    );
    assert_eq!(
        reason(StepEnd::TimedOut, None, false, Some(RateLimited), false, slow),
        REASON_TIMEOUT
    );
    assert_eq!(
        reason(StepEnd::Cancelled, None, false, Some(RateLimited), false, fast),
        "cancelled"
    );
    for r in [
        REASON_LAUNCH_REJECTED,
        REASON_PROVIDER_EXHAUSTED,
        REASON_RATE_LIMITED,
        REASON_SANDBOX_UNAVAILABLE,
        REASON_PROBE_FAILED,
        REASON_ALREADY_JUDGED,
        REASON_CLAIMED,
        REASON_SPAWN_FAILED,
    ] {
        assert!(!recorded(r), "{r} must not stamp a record");
    }
    // Everything the never-started reasons outrank still wins over the probe.
    assert_eq!(reason(exit78, probe.as_ref(), true, None, false, slow), REASON_LAUNCH_REJECTED);
    assert_eq!(
        reason(
            StepEnd::Exited(Some(1)),
            probe.as_ref(),
            false,
            Some(ProviderRefusal::Exhausted),
            false,
            slow
        ),
        REASON_PROVIDER_EXHAUSTED
    );
    assert_eq!(
        reason(StepEnd::TimedOut, probe.as_ref(), false, None, false, slow),
        REASON_TIMEOUT
    );
    assert_eq!(
        reason(StepEnd::Cancelled, probe.as_ref(), false, None, false, fast),
        "cancelled"
    );

    // A Judge that ran stays bounded: a late exit 78, an exit 78 that wrote a
    // line, any other fast exit, a timeout (even a flagged one) and a cancel.
    assert_eq!(reason(exit78, None, false, None, false, slow), "exited");
    assert_eq!(reason(exit78, crashed.as_ref(), false, None, false, fast), "exited");
    assert_eq!(reason(StepEnd::Exited(Some(1)), None, false, None, false, fast), "exited");
    assert_eq!(reason(StepEnd::Exited(Some(0)), None, false, None, false, fast), "exited");
    assert_eq!(
        reason(StepEnd::TimedOut, None, false, Some(ProviderRefusal::Exhausted), false, slow),
        REASON_TIMEOUT
    );
    assert_eq!(
        reason(StepEnd::Cancelled, None, true, Some(ProviderRefusal::Exhausted), false, fast),
        "cancelled"
    );
    // A sandbox flag never rewrites a timeout or a cancel: those spent the
    // ceiling or were the operator's act, and still record.
    assert_eq!(reason(StepEnd::TimedOut, None, false, None, true, slow), REASON_TIMEOUT);
    assert_eq!(reason(StepEnd::Cancelled, None, false, None, true, fast), "cancelled");
    for r in ["exited", REASON_TIMEOUT] {
        assert!(recorded(r), "{r} must still stamp a record");
    }
}

#[test]
fn a_sandbox_unavailable_terminal_record_is_read_from_this_steps_own_region() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("step.log");
    let record = |category: &str| {
        format!(
            "# LOOM_TERMINAL_RESULT v=2 provider=codex account=agent-4 category={category} \
             exit_code=0 model=none\n"
        )
    };
    let header =
        |id: &str| format!("==== loom-daemon dispatch: t sweep_id={id} item=4 step=curator ====\n");
    std::fs::write(
        &log,
        format!(
            "{}{}{}{}",
            header("step-curator-4-1"),
            record("SANDBOX_UNAVAILABLE"),
            header("step-curator-4-2"),
            record("SUCCESS")
        ),
    )
    .unwrap();
    assert!(!sandbox_unavailable_in(&log, "step-curator-4-2"));
    assert!(sandbox_unavailable_in(&log, "step-curator-4-1"));

    // A prefix match or a transcript mention of the earlier id cannot lend
    // it the next dispatch's refusal.
    std::fs::write(
        &log,
        format!(
            "{}{}sweep_id=step-curator-4-1\n{}",
            header("step-curator-4-1"),
            header("step-curator-4-10"),
            record("SANDBOX_UNAVAILABLE")
        ),
    )
    .unwrap();
    assert!(!sandbox_unavailable_in(&log, "step-curator-4-1"));
    assert!(sandbox_unavailable_in(&log, "step-curator-4-10"));
    // Prose about a sandbox with no record is no verdict, and neither is an
    // unreadable log.
    std::fs::write(
        &log,
        format!(
            "{}bwrap: No permissions to create a new namespace\n",
            header("step-curator-4-1")
        ),
    )
    .unwrap();
    assert!(!sandbox_unavailable_in(&log, "step-curator-4-1"));
    assert!(!sandbox_unavailable_in(&dir.path().join("none.log"), "step-curator-4-1"));
}

#[test]
fn a_typed_launcher_receipt_skips_the_sandbox_fallback() {
    let reported = Some("preflight_role_admission");
    let rejected = StepEnd::Exited(Some(78));
    let typed = step_exit_evidence(rejected, None, reported, || {
        panic!("an authoritative launcher report must skip the terminal fallback")
    });
    assert_eq!(typed, (reported, false));

    let clean_exit = StepEnd::Exited(Some(0));
    assert_eq!(step_exit_evidence(clean_exit, None, reported, || true), (None, true));

    let recorded = StepOutcomeLine {
        role: "curator".into(),
        target: 2,
        class: StepOutcomeClass::Noop,
        reason: "no_changes".into(),
    };
    assert_eq!(step_exit_evidence(rejected, Some(&recorded), reported, || false), (None, false));
}

#[test]
fn a_steps_end_maps_to_the_role_ticks_outcome() {
    let noop = parse_outcome_line("LOOM_STEP_OUTCOME role=c target=1 class=noop reason=x");
    let failed = parse_outcome_line("LOOM_STEP_OUTCOME role=c target=1 class=failed reason=x");
    let verdict = parse_outcome_line("LOOM_STEP_OUTCOME role=c target=1 class=verdict reason=x");
    let judge = StepRole::Judge;
    assert_eq!(
        tick_outcome(judge, StepEnd::Exited(Some(0)), noop.as_ref()),
        RoleTickOutcome::Success
    );
    assert_eq!(
        tick_outcome(judge, StepEnd::Exited(None), noop.as_ref()),
        RoleTickOutcome::Success
    );
    assert_eq!(tick_outcome(judge, StepEnd::Exited(Some(0)), None), RoleTickOutcome::Success);
    for role in [StepRole::Builder, judge] {
        assert_eq!(
            tick_outcome(role, StepEnd::Exited(Some(0)), verdict.as_ref()),
            RoleTickOutcome::Success,
            "{role:?}"
        );
    }
    for (role, end, line) in [
        (judge, StepEnd::Exited(Some(0)), failed.as_ref()),
        (judge, StepEnd::Exited(Some(1)), None),
        (judge, StepEnd::Exited(None), None),
        (judge, StepEnd::TimedOut, noop.as_ref()),
        (judge, StepEnd::Cancelled, None),
        (StepRole::Builder, StepEnd::Exited(Some(0)), noop.as_ref()),
        (StepRole::Builder, StepEnd::Exited(None), noop.as_ref()),
        (StepRole::Builder, StepEnd::Exited(Some(0)), None),
    ] {
        assert!(
            matches!(tick_outcome(role, end, line), RoleTickOutcome::Failure(_)),
            "{role:?} {end:?} {line:?}"
        );
    }
}

/// #12500: a Builder step that exits 0 with no PR is not a success, and its
/// failure text carries the line's reason.
#[test]
fn a_builder_that_opens_no_pr_reports_no_pr_with_its_reason() {
    let noop =
        parse_outcome_line("LOOM_STEP_OUTCOME role=builder target=1 class=noop reason=ci_pending");
    assert_eq!(
        tick_outcome(StepRole::Builder, StepEnd::Exited(Some(0)), noop.as_ref()),
        RoleTickOutcome::Failure("no_pr: ci_pending".to_string())
    );
    let class = |line: Option<&_>| {
        step_failure(StepRole::Builder, StepEnd::Exited(Some(0)), line, None)
            .map(|f| f.class().to_string())
    };
    assert_eq!(class(noop.as_ref()).as_deref(), Some("step-no-pr"));
    assert_eq!(class(None).as_deref(), Some("step-no-outcome-line"));
    assert_eq!(
        step_failure(StepRole::Judge, StepEnd::Exited(Some(0)), noop.as_ref(), None)
            .map(|f| f.class().to_string()),
        None
    );
}

/// #12480: every failing branch of `tick_outcome` has its own closed class,
/// and `step_failure` is `Some` exactly when `tick_outcome` fails.
#[test]
fn a_failed_steps_end_maps_to_its_own_class() {
    let noop = parse_outcome_line("LOOM_STEP_OUTCOME role=c target=1 class=noop reason=x");
    let failed = parse_outcome_line("LOOM_STEP_OUTCOME role=c target=1 class=failed reason=a b");
    let judge = StepRole::Judge;
    let class =
        |end, line: Option<&_>| step_failure(judge, end, line, None).map(|f| f.class().to_string());
    assert_eq!(class(StepEnd::TimedOut, noop.as_ref()).as_deref(), Some("step-timed-out"));
    assert_eq!(class(StepEnd::Cancelled, None).as_deref(), Some("step-cancelled"));
    assert_eq!(
        class(StepEnd::Exited(Some(0)), failed.as_ref()).as_deref(),
        Some("step-outcome-failed")
    );
    assert_eq!(class(StepEnd::Exited(Some(7)), None).as_deref(), Some("step-exit-nonzero"));
    assert_eq!(
        step_failure(judge, StepEnd::Exited(Some(7)), None, None)
            .unwrap()
            .exit_code(),
        Some(7)
    );
    assert_eq!(class(StepEnd::Exited(None), None).as_deref(), Some("step-status-unknown"));
    assert_eq!(class(StepEnd::Exited(Some(0)), noop.as_ref()), None);
    assert_eq!(class(StepEnd::Exited(None), noop.as_ref()), None);
    for role in [judge, StepRole::Builder] {
        for end in [
            StepEnd::Exited(Some(0)),
            StepEnd::Exited(Some(2)),
            StepEnd::Exited(None),
            StepEnd::TimedOut,
            StepEnd::Cancelled,
        ] {
            for line in [None, noop.as_ref(), failed.as_ref()] {
                assert_eq!(
                    step_failure(role, end, line, None).is_some(),
                    matches!(tick_outcome(role, end, line), RoleTickOutcome::Failure(_)),
                    "{role:?} {end:?} {line:?}"
                );
            }
        }
    }
}

/// #13966: a step whose provider feedback said its api-key seat was
/// exhausted carries the exhaustion class instead of its exit shape — the
/// launch never had a working credential — but a cancelled step keeps the
/// operator's own class, and a successful end stays successful. #16599: a
/// step whose launch ended on a rate limit carries `step-rate-limited`, with
/// the same precedence.
#[test]
fn a_provider_exhausted_step_carries_the_exhaustion_class() {
    use ProviderRefusal::{Exhausted, RateLimited};
    let class = |refusal, end, line: Option<&_>| {
        step_failure(StepRole::Builder, end, line, refusal).map(|f| f.class().to_string())
    };
    assert_eq!(
        class(Some(Exhausted), StepEnd::Exited(Some(1)), None).as_deref(),
        Some("step-provider-exhausted")
    );
    assert_eq!(
        class(Some(RateLimited), StepEnd::Exited(Some(1)), None).as_deref(),
        Some("step-rate-limited")
    );
    // The exit code still rides `exit_code`, never the class.
    assert_eq!(
        step_failure(StepRole::Builder, StepEnd::Exited(Some(1)), None, Some(Exhausted))
            .unwrap()
            .exit_code(),
        Some(1)
    );
    assert_eq!(
        step_failure(StepRole::Builder, StepEnd::Exited(Some(1)), None, Some(RateLimited))
            .unwrap()
            .exit_code(),
        Some(1)
    );
    // Even a line the session did write, and a timeout, reclass to it.
    let failed = parse_outcome_line("LOOM_STEP_OUTCOME role=builder target=1 class=failed");
    for (refusal, expected) in [
        (Exhausted, "step-provider-exhausted"),
        (RateLimited, "step-rate-limited"),
    ] {
        assert_eq!(
            class(Some(refusal), StepEnd::Exited(Some(1)), failed.as_ref()).as_deref(),
            Some(expected)
        );
        assert_eq!(class(Some(refusal), StepEnd::TimedOut, None).as_deref(), Some(expected));
        // A cancel is the operator's act.
        assert_eq!(
            class(Some(refusal), StepEnd::Cancelled, None).as_deref(),
            Some("step-cancelled")
        );
        // A Judge's clean exit is not a failure (a Builder's clean exit
        // without a line is one, #12500, and reclasses).
        let judge_class = |refusal, end| {
            step_failure(StepRole::Judge, end, None, refusal).map(|f| f.class().to_string())
        };
        assert_eq!(judge_class(Some(refusal), StepEnd::Exited(Some(0))), None);
        assert_eq!(class(Some(refusal), StepEnd::Exited(Some(0)), None).as_deref(), Some(expected));
    }
    // Without the evidence the shapes are unchanged.
    assert_eq!(
        class(None, StepEnd::Exited(Some(1)), None).as_deref(),
        Some("step-exit-nonzero")
    );
}

/// #16273: only a SIGKILL-shaped end (137) whose scope hit its memory
/// #16273: only a SIGKILL-shaped end (137) whose scope hit its memory
/// ceiling is a memory-ceiling death; a timeout, a cancel, any other exit,
/// or a plain SIGKILL with no ceiling behind it keeps its class.
#[test]
fn a_sigkill_behind_a_scope_at_its_ceiling_is_a_memory_ceiling_death() {
    use crate::ram_peaks::{MemoryEvents, ScopeMemory};
    let killed = ScopeMemory {
        peak_bytes: 8,
        limit_bytes: Some(8),
        events: MemoryEvents {
            max: 2,
            oom_kill: 1,
        },
    };
    let plain = ScopeMemory {
        events: MemoryEvents::default(),
        ..killed
    };
    let ceiling = |end, memory| super::capture::step_memory_ceiling(end, memory);
    assert_eq!(
        ceiling(StepEnd::Exited(Some(137)), Some(&killed)),
        Some(killed),
        "the kernel's kill at the ceiling"
    );
    let touched = ScopeMemory {
        events: MemoryEvents {
            max: 1,
            oom_kill: 0,
        },
        ..killed
    };
    assert_eq!(
        ceiling(StepEnd::Exited(Some(137)), Some(&touched)),
        Some(touched),
        "a limit touched, no kill counted at the last read"
    );
    assert_eq!(ceiling(StepEnd::Exited(Some(137)), Some(&plain)), None, "a plain SIGKILL");
    assert_eq!(ceiling(StepEnd::Exited(Some(137)), None), None, "no scope to read");
    for end in [
        StepEnd::Exited(Some(1)),
        StepEnd::Exited(None),
        StepEnd::TimedOut,
        StepEnd::Cancelled,
    ] {
        assert_eq!(ceiling(end, Some(&killed)), None, "{end:?} is not the kill's shape");
    }
    assert_eq!(super::capture::exit_code_of(StepEnd::Exited(Some(137))), Some(137));
    assert_eq!(super::capture::exit_code_of(StepEnd::TimedOut), None);
    assert_eq!(super::capture::exit_code_of(StepEnd::Cancelled), None);
    // The end's fold: the sized failure replaces the exit shape on both
    // vocabularies, and carries the code and the two sizes.
    let failure = crate::observability::lifecycle::RoleFailure::memory_ceiling(
        &killed,
        super::capture::exit_code_of(StepEnd::Exited(Some(137))),
    );
    assert_eq!(failure.class(), crate::observability::lifecycle::MEMORY_CEILING_CLASS);
    assert_eq!(failure.exit_code(), Some(137));
    assert_eq!(failure.scope(), Some((8, Some(8))));
}

/// #13966 / #16599: the bridge-to-end hand-off is a take-once read of a
/// bounded map, and it carries the cause.
#[test]
fn a_noted_provider_refusal_is_taken_once() {
    let id = "step-builder-13966-take-once";
    let take = super::capture::take_step_provider_refusal;
    assert_eq!(take(id), None, "nothing noted yet");
    super::capture::note_step_provider_refusal(id, ProviderRefusal::Exhausted, None);
    assert_eq!(take(id), Some((ProviderRefusal::Exhausted, None)), "the end reads it once");
    assert_eq!(take(id), None, "and it is gone");
    super::capture::note_step_provider_refusal(id, ProviderRefusal::RateLimited, None);
    assert_eq!(take(id), Some((ProviderRefusal::RateLimited, None)), "the cause rides along");
    assert_eq!(take(id), None, "taken once, whatever the cause");
}
/// Capture parity with role ticks (#11877): a step's end writes the same
/// `role_tick.outcome` record a role tick of that role writes.
#[test]
#[serial]
fn a_steps_end_writes_the_role_ticks_outcome_record() {
    let dir = tempdir().unwrap();
    std::env::remove_var(crate::sweep_outcomes::ROLE_TICK_TELEMETRY_JOURNAL_PATH_ENV);
    emit_step_capture(&StepCapture {
        runtime: None,
        root: dir.path().to_path_buf(),
        role: StepRole::ChampionMerge,
        item: 8,
        sweep_id: "step-champion_merge-8-1".into(),
        trace_context: None,
        started_at: Utc::now() - chrono::Duration::seconds(30),
        outcome: RoleTickOutcome::Success,
        step_outcome: Some(("noop".into(), "already_judged".into())),
        failure: None,
        model: "opus".into(),
        effort: "high".into(),
        stage: "champion_merge".into(),
        log_path: dir.path().join("step-champion_merge-8.log"),
        usage: None,
    });
    let journal = crate::sweep_outcomes::default_role_tick_telemetry_path(dir.path());
    let records = crate::sweep_outcomes::read_all_role_tick_outcomes(&journal);
    assert_eq!(records.len(), 1, "{journal:?}");
    assert_eq!(records[0].role, "champion");
    assert_eq!(records[0].model.as_deref(), Some("opus"));
    assert_eq!(records[0].source.as_deref(), Some(crate::telemetry::ROLE_TICK_SOURCE_STEP));
    assert_eq!(records[0].sweep_id.as_deref(), Some("step-champion_merge-8-1"));
    // #12362: the class and reason `tick_outcome` collapses ride additively.
    assert_eq!(records[0].step_class.as_deref(), Some("noop"));
    assert_eq!(records[0].step_reason.as_deref(), Some("already_judged"));
    assert_eq!(records[0].result, crate::telemetry::RoleTickResult::Success);
}

/// #14168: a step that wrote no parseable outcome line records
/// `step_class="none"` on its `role_tick.outcome` record — "no outcome" is
/// countable, not an absence — with no `step_reason`.
#[test]
#[serial]
fn a_step_with_no_outcome_line_records_none_on_its_record() {
    let dir = tempdir().unwrap();
    std::env::remove_var(crate::sweep_outcomes::ROLE_TICK_TELEMETRY_JOURNAL_PATH_ENV);
    emit_step_capture(&StepCapture {
        runtime: None,
        root: dir.path().to_path_buf(),
        role: StepRole::Judge,
        item: 9,
        sweep_id: "step-judge-9-1".into(),
        trace_context: None,
        started_at: Utc::now() - chrono::Duration::seconds(30),
        outcome: RoleTickOutcome::Success,
        step_outcome: Some(step_outcome_projection(None)),
        failure: None,
        model: "opus".into(),
        effort: "high".into(),
        stage: "judge".into(),
        log_path: dir.path().join("step-judge-9.log"),
        usage: None,
    });
    let journal = crate::sweep_outcomes::default_role_tick_telemetry_path(dir.path());
    let records = crate::sweep_outcomes::read_all_role_tick_outcomes(&journal);
    assert_eq!(records.len(), 1, "{journal:?}");
    assert_eq!(records[0].step_class.as_deref(), Some("none"));
    assert_eq!(records[0].step_reason.as_deref(), None);
}

/// Review item 4: a step found dead at startup runs the step end too, so the
/// leases it listed are reaped and its lease file is not left behind.
#[test]
#[serial]
fn a_step_found_dead_at_startup_runs_its_end() {
    let dir = tempdir().unwrap();
    let mut reg =
        crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir.path(), "", 0);
    let id = "step-judge-31-1";
    let file = crate::pr_lease_reap::path_for(dir.path(), id);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, format!("31 judge host-a {id}\n")).unwrap();
    let owner = crate::sweep_registry::LockOwner::new(31, 1, id);
    reg.restore_dead_step_at_startup(31, StepRole::Judge, &owner);
    assert!(
        crate::sweep_registry::test_support::wait_for_condition(30_000, || !file.exists()),
        "the dead step's lease file is reaped and removed"
    );
}

/// #16163: a Judge step whose seat's sandbox refused every tool call exits 0
/// having reviewed nothing (`SANDBOX_UNAVAILABLE`, #14455). `end_step` reaps
/// the lease the daemon preclaimed for it as `sandbox_unavailable` — the token
/// the ledger charges the item nothing for — so `lease pr reap` writes no
/// no-verdict record and no host's next Judge is held for the seat's fault.
/// The reason is read off the reap child's own argv, so a `never_started_reason`
/// that `end_step` forgot to feed shows up here as `exited`. A record left by
/// an earlier dispatch of the same item grants nothing: that step ran, and its
/// reap stays `exited`.
#[test]
#[serial]
fn a_sandbox_unavailable_judge_step_reaps_its_lease_as_sandbox_unavailable() {
    use crate::pr_lease_reap::REASON_SANDBOX_UNAVAILABLE;
    use crate::step_dispatch::outcome_ledger::SANDBOX_UNAVAILABLE;
    const ITEM: u32 = 16_163;
    let id = "step-judge-16163-1";
    for (recorded_by, expected) in [
        (id, REASON_SANDBOX_UNAVAILABLE),
        ("step-judge-16163-0", "exited"),
    ] {
        let dir = tempdir().unwrap();
        let mut reg =
            crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir.path(), "", 0);
        // The adapter's terminal record in the step's log: the sandbox refused
        // every tool call, and that session exited 0 having run nothing. No
        // `LOOM_STEP_OUTCOME` line of its own — the per-item log carries the
        // record under `recorded_by`'s dispatch header, this step's or an
        // earlier one's.
        let log = reg.compute_step_log_path(ITEM, StepRole::Judge);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!(
                "==== loom-daemon dispatch: t sweep_id={recorded_by} item={ITEM} step=judge ====\n\
                 # LOOM_TERMINAL_RESULT v=2 provider=codex account=agent-1 \
                 category=SANDBOX_UNAVAILABLE exit_code=0 model=none\n"
            ),
        )
        .unwrap();
        // The Judge lease the daemon preclaimed at spawn, still listed.
        let file = crate::pr_lease_reap::path_for(dir.path(), id);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("{ITEM} judge host-a {id}\n")).unwrap();
        // A stand-in for `loom-daemon lease pr reap`, recording its argv.
        let argv_log = dir.path().join("reap-argv.log");
        let fake_daemon = dir.path().join("fake-loom-daemon.sh");
        std::fs::write(
            &fake_daemon,
            format!(
                "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                argv_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_daemon).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_daemon, perms).unwrap();
        let _bin = crate::pr_lease_reap::daemon_bin_for_test(fake_daemon);

        let line =
            reg.end_step(id, ITEM, StepRole::Judge, Utc::now(), StepEnd::Exited(Some(0)), None);
        let own = recorded_by == id;
        assert_eq!(
            line.is_some(),
            own,
            "only the step's own record synthesizes the failed line: {line:?}"
        );
        if let Some(line) = &line {
            assert_eq!(
                (line.class, line.reason.as_str()),
                (StepOutcomeClass::Failed, SANDBOX_UNAVAILABLE)
            );
        }
        assert!(
            crate::sweep_registry::test_support::wait_for_condition(30_000, || {
                std::fs::read_to_string(&argv_log).unwrap_or_default().contains(&format!(
                    "lease pr reap {ITEM} --role judge --host host-a --sweep-id {id} --reason {expected} "
                ))
            }),
            "record from {recorded_by}: the reap must carry `{expected}`: {}",
            std::fs::read_to_string(&argv_log).unwrap_or_default()
        );
        assert!(
            crate::sweep_registry::test_support::wait_for_condition(30_000, || !file.exists()),
            "the lease is reaped and its file removed, as for any other end"
        );
    }
}

#[test]
#[serial]
fn a_pool_refusal_clears_the_previous_model_limit_step_down() {
    use crate::sweep_registry::model_limit_kill::{observe_step_end, step_down, EndKind};

    let dir = tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    let root = reg.config.workspace_root.clone();
    write_config(&root, r#"{"autonomous":{"modelFallback":{"enabled":true}}}"#);
    let item = 16_599;
    let log = dir.path().join("previous.log");
    std::fs::write(&log, "You've hit your Fable limit.").unwrap();
    assert!(observe_step_end(&root, item, "builder", &log, EndKind::Died));
    assert!(step_down(&root, item, "builder", "fable", "fable").is_some());

    let id = "step-builder-16599-model-redraw";
    super::capture::note_step_provider_refusal(id, ProviderRefusal::RateLimited, None);
    reg.end_step(id, item, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(1)), None);
    assert!(step_down(&root, item, "builder", "fable", "fable").is_none());
    let _ = super::ended::take(&root);
}

/// #16599: a Judge step that read the PR and then died on the captured Z.ai
/// `1302` — its provider's transient request limit — ends on `rate_limited`
/// all the way through. The exit-time feedback hands the refusal to the
/// step's own end, which reaps the lease under that token (so `lease pr reap`
/// writes no no-verdict record: the run died on the provider, not on the PR)
/// and queues the step for the ledger as the uncharged refusal — though the
/// Judge did start work, so it is no launch rejection. The reason is read
/// off the reap child's own argv and the queued step, so a bridge or a
/// `never_started_reason` that dropped the cause shows up here.
#[test]
#[serial]
fn a_judge_step_ending_on_a_rate_limit_reaps_and_queues_as_rate_limited() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    use crate::api_keys_pool::{ingest::LAUNCH_RECORD_PREFIX, paths, registry as keys};
    use crate::pr_lease_reap::REASON_RATE_LIMITED;
    use crate::step_dispatch::outcome_ledger::{self, OutcomeClass};
    const ITEM: u32 = 16_599;
    let id = "step-judge-16599-1";
    let dir = tempdir().unwrap();
    let mut reg =
        crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir.path(), "", 0);
    // The pool seat, and the step's log: a pool launch that read the PR (one
    // completed model step) and then got the 1302 on its next request.
    let pool = paths::per_repo_api_keys_dir(&reg.config.workspace_root);
    keys::add(&pool, "loomtest", "rate-seat", "LOOM_TEST_KEY_16599", "fake-key", false).unwrap();
    let launch = serde_json::json!({
        "schema": 1, "runtime": "opencode", "model": "glm-5.3-flash",
        "credentialSource": "pool", "credentialProvider": "loomtest",
        "credentialAccount": "rate-seat",
    });
    let step = [
        r#"{"type":"text","text":"Reviewing the diff"}"#,
        r#"{"type":"tool_use","tool":"loom_read","input":{"path":"span.rs"}}"#,
        r#"{"type":"tool_result","tool":"loom_read","output":"…"}"#,
        r#"{"type":"step_finish","tool":"loom_read"}"#,
    ]
    .join("\n");
    let log = reg.compute_step_log_path(ITEM, StepRole::Judge);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(
        &log,
        format!(
            "==== loom-daemon dispatch: t sweep_id={id} item={ITEM} step=judge ====\n\
             {LAUNCH_RECORD_PREFIX}{launch}\n# LOOM_CLI_START runtime=opencode\n\
             {step}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n"
        ),
    )
    .unwrap();
    reg.entries.insert(
        id.to_string(),
        SweepInfo {
            token_name: UNKNOWN_TOKEN_NAME.to_string(),
            runtime: "opencode".into(),
            ..SweepInfo::test_fixture(
                id.to_string(),
                SweepKind::Step {
                    item: ITEM,
                    role: StepRole::Judge,
                },
                2_147_483_640,
                log,
            )
        },
    );
    // The Judge lease the daemon preclaimed at spawn, still listed.
    let file = crate::pr_lease_reap::path_for(dir.path(), id);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, format!("{ITEM} judge host-a {id}\n")).unwrap();
    // A stand-in for `loom-daemon lease pr reap`, recording its argv.
    let argv_log = dir.path().join("reap-argv.log");
    let fake_daemon = dir.path().join("fake-loom-daemon.sh");
    std::fs::write(
        &fake_daemon,
        format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            argv_log.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake_daemon).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_daemon, perms).unwrap();
    let _bin = crate::pr_lease_reap::daemon_bin_for_test(fake_daemon);

    // The reaper's death pass: the exit-time provider feedback, then the end.
    reg.apply_provider_health_feedback(&id.to_string(), Some(1));
    let line = reg.end_step(id, ITEM, StepRole::Judge, Utc::now(), StepEnd::Exited(Some(1)), None);
    assert!(line.is_none(), "the provider ended the session before it wrote a line");

    // The ledger's input: the refusal, under its own token, and no claim
    // that the step never started.
    let queued = super::ended::take(&reg.config.workspace_root);
    let [ended] = queued
        .try_into()
        .expect("one ended step queued for the ledger");
    assert_eq!(ended.provider_refusal, Some(ProviderRefusal::RateLimited));
    assert!(!ended.attempt.launch_rejected, "the Judge did start work");
    let run = crate::step_dispatch::step_end::run_of(&ended, None, None);
    assert_eq!(run.outcome.class, OutcomeClass::Refused);
    assert_eq!(run.outcome.reason, outcome_ledger::RATE_LIMITED);
    assert_eq!(REASON_RATE_LIMITED, outcome_ledger::RATE_LIMITED);
    assert_eq!(
        outcome_ledger::effect_of(
            StepRole::Judge,
            &run.outcome,
            run.ran_for,
            &outcome_ledger::LedgerConfig::default(),
        ),
        outcome_ledger::Effect::Uncharged
    );

    // The lease reap carries the token, so the backstop records nothing.
    assert!(
        crate::sweep_registry::test_support::wait_for_condition(30_000, || {
            std::fs::read_to_string(&argv_log)
                .unwrap_or_default()
                .contains(&format!(
                    "lease pr reap {ITEM} --role judge --host host-a --sweep-id {id} --reason {REASON_RATE_LIMITED} "
                ))
        }),
        "the reap must carry `{REASON_RATE_LIMITED}`: {}",
        std::fs::read_to_string(&argv_log).unwrap_or_default()
    );
    assert!(
        !std::fs::read_to_string(&argv_log)
            .unwrap_or_default()
            .contains("--reason exited"),
        "the step's own token, never the plain exit"
    );
}

/// #17033: a Champion merge step can end without releasing the lease the
/// daemon pre-claimed for it — it may believe that lease is not its own, or
/// die on its release — and its reap used to record `outcome=none` whatever
/// the step had said. The reap now carries the outcome the step wrote in its
/// own dispatch's section of the log: its `CHAMPION-STEP` word and, for a
/// stop, the gate it named, so the record on the PR says why the merge did
/// not happen. Every gate of the closed set rides it, the placement stop
/// included; a step that wrote no line, or whose line sits in another
/// dispatch's section, has nothing to carry and reaps as before.
#[test]
#[serial]
fn a_champion_merge_step_that_stops_at_a_gate_reaps_its_lease_with_its_outcome_and_gate() {
    use crate::observability::step_verdict::champion::STOP_REASONS;
    const ITEM: u32 = 17_033;
    const ID: &str = "step-champion_merge-17033-1";
    let header = |id: &str| {
        format!("==== loom-daemon dispatch: t sweep_id={id} item={ITEM} step=champion_merge ====\n")
    };
    // End the step over `log` (the per-item log's whole text) with the
    // Champion lease still listed, and return the reap child's own argv.
    let reap_argv = |log: &str, reason: &str| -> String {
        let dir = tempdir().unwrap();
        let mut reg =
            crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir.path(), "", 0);
        let path = reg.compute_step_log_path(ITEM, StepRole::ChampionMerge);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, log).unwrap();
        let file = crate::pr_lease_reap::path_for(dir.path(), ID);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("{ITEM} champion host-a {ID}\n")).unwrap();
        let argv_log = dir.path().join("reap-argv.log");
        let fake_daemon = dir.path().join("fake-loom-daemon.sh");
        std::fs::write(
            &fake_daemon,
            format!(
                "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                argv_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_daemon).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_daemon, perms).unwrap();
        let _bin = crate::pr_lease_reap::daemon_bin_for_test(fake_daemon);

        let line = reg.end_step(
            ID,
            ITEM,
            StepRole::ChampionMerge,
            Utc::now(),
            StepEnd::Exited(Some(0)),
            None,
        );
        assert_eq!(
            line.as_ref().map(|line| line.reason.as_str()),
            (reason == "sandbox_unavailable").then_some(reason),
            "{line:?}"
        );
        let prefix = format!(
            "lease pr reap {ITEM} --role champion --host host-a --sweep-id {ID} --reason {reason} "
        );
        assert!(
            crate::sweep_registry::test_support::wait_for_condition(30_000, || {
                std::fs::read_to_string(&argv_log)
                    .unwrap_or_default()
                    .contains(&prefix)
            }),
            "the lease is reaped: {}",
            std::fs::read_to_string(&argv_log).unwrap_or_default()
        );
        std::fs::read_to_string(&argv_log).unwrap()
    };
    let reaped_with = |log: &str, outcome: &str, gate: Option<&str>| {
        let mut want = format!("--reason exited --outcome {outcome} ");
        if let Some(gate) = gate {
            want.push_str(&format!("--gate {gate} "));
        }
        let argv = reap_argv(log, "exited");
        assert!(argv.contains(&want), "want `{want}`: {argv}");
        argv
    };

    // Every stop gate of the closed set, and a `merge-pr.sh` exit code.
    let mut gates: Vec<&str> = STOP_REASONS.to_vec();
    gates.extend(["merge_rc3", "merge_rc9"]);
    for (gate, outcome) in gates
        .iter()
        .flat_map(|gate| [(*gate, "skipped"), (*gate, "requeued")])
    {
        let log = format!(
            "{}I did not merge #{ITEM}.\nCHAMPION-STEP mode=pr item={ITEM} outcome={outcome} reason={gate}\n",
            header(ID)
        );
        reaped_with(&log, outcome, Some(gate));
    }
    // The word is the session's own: the placement stop's fold replaces it,
    // the lease keeps it.
    let log = format!(
        "{}CHAMPION-STEP mode=pr item={ITEM} outcome=skipped reason=broker_unavailable\n",
        header(ID)
    );
    reaped_with(&log, "skipped", Some("broker_unavailable"));
    // A non-stop word carries no gate; a runtime's JSON text event wraps the
    // line and the word still rides.
    let log = format!(
        "{}{{\"type\":\"text\",\"text\":\"CHAMPION-STEP mode=pr item={ITEM} outcome=held\"}}\n",
        header(ID)
    );
    let argv = reaped_with(&log, "held", None);
    assert!(!argv.contains("--gate"), "{argv}");

    let result = serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false,
        "result": format!("CHAMPION-STEP mode=pr item={ITEM} outcome=skipped reason=ci_pending"),
    });
    let log =
        format!("{}# LOOM_CLI_START runtime=claude output_format=json\n{result}\n", header(ID));
    reaped_with(&log, "skipped", Some("ci_pending"));

    // The completed reply and the adapter's sandbox diagnosis describe
    // different parts of the same run. Both reach the reap.
    let log = format!(
        "{}# LOOM_CLI_START runtime=codex stdout_capture=reply capture_lines=1\n\
         \n# LOOM_CODEX_STDOUT_BEGIN reply\n\
         CHAMPION-STEP mode=pr item={ITEM} outcome=skipped reason=facts_unread\n\
         # LOOM_CODEX_STDOUT_END reply\n\
         # LOOM_TERMINAL_RESULT v=2 provider=codex account=agent-1 \
         category=SANDBOX_UNAVAILABLE exit_code=0 model=none\n",
        header(ID)
    );
    let argv = reap_argv(&log, "sandbox_unavailable");
    assert!(
        argv.contains("--reason sandbox_unavailable --outcome skipped --gate facts_unread "),
        "{argv}"
    );

    // Nothing to carry: no line at all.
    let argv = reap_argv(&format!("{}the session said nothing\n", header(ID)), "exited");
    assert!(argv.contains("--reason exited --workspace "), "{argv}");
    assert!(!argv.contains("--outcome"), "{argv}");
    // A line of an earlier dispatch is not this step's.
    let argv = reap_argv(
        &format!(
            "{}CHAMPION-STEP mode=pr item={ITEM} outcome=skipped reason=guard_refused\n{}",
            header("step-champion_merge-17033-0"),
            header(ID)
        ),
        "exited",
    );
    assert!(!argv.contains("--outcome"), "{argv}");
    // Another item's line is not this step's either.
    let argv = reap_argv(
        &format!(
            "{}CHAMPION-STEP mode=pr item=17032 outcome=skipped reason=guard_refused\n",
            header(ID)
        ),
        "exited",
    );
    assert!(!argv.contains("--outcome"), "{argv}");
}

/// Only a Builder step's child is told the issue claim is its invoker's:
/// every other step holds the role-keyed lease alone.
#[test]
#[serial]
fn only_a_builder_step_names_its_item_as_the_owned_claim() {
    let dir = tempdir().unwrap();
    let (reg, record) = fixture_registry(dir.path());
    let registry = Arc::new(Mutex::new(reg));
    let builder = SweepRegistry::spawn_step_unlocked(
        &registry,
        &StepSpawnRequest::new(9_105, StepRole::Builder),
    )
    .unwrap();
    let recorded = assert_child_wrote(&record, &format!("LOOM_SWEEP_ID={}", builder.sweep_id));
    assert!(recorded.contains("LOOM_SWEEP_CLAIM_OWNED=9105"), "{recorded}");
    let curator = SweepRegistry::spawn_step_unlocked(
        &registry,
        &StepSpawnRequest::new(9_106, StepRole::Curator),
    )
    .unwrap();
    let recorded = assert_child_wrote(&record, &format!("LOOM_SWEEP_ID={}", curator.sweep_id));
    // This launch's own record: from its `argv:` line to its sweep id.
    let block = recorded[..recorded
        .find(&format!("LOOM_SWEEP_ID={}", curator.sweep_id))
        .unwrap()]
        .rsplit("argv:")
        .next()
        .unwrap_or_default();
    assert!(block.contains("LOOM_SWEEP_CLAIM_OWNED=unset"), "{block}");
    cancel_all_shared(&registry);
}

// ---- workspace role command (#12048) ----------------------------------------

/// Refusal precedes the local claim. The warning re-arms once the command resolves.
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn a_step_without_its_role_command_is_refused_before_any_lock() {
    use crate::env_test_support::EnvGuard;
    let dir = tempdir().unwrap();
    let _pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let _runtime = EnvGuard::set("LOOM_RUNTIME_JUDGE", "claude");
    let profile = dir.path().join("profile");
    let _profile = EnvGuard::set("CLAUDE_CONFIG_DIR", &profile);
    let (gh, calls) = fake_ci_gh(dir.path());
    let (reg, record) = judge_spawn_registry(dir.path(), gh);
    let command = reg.config.role_command_path(StepRole::Judge);
    std::fs::remove_file(&command).unwrap();
    let registry = Arc::new(Mutex::new(reg));
    let request = StepSpawnRequest::new(7, StepRole::Judge);
    for _ in 0..2 {
        let (result, signals) = capture(|| SweepRegistry::spawn_step_unlocked(&registry, &request));
        assert_eq!(
            result
                .unwrap_err()
                .downcast::<StepRefusal>()
                .unwrap()
                .reason,
            UNRESOLVED
        );
        assert_eq!(step_span_reason(&signals.spans), [("refused".into(), UNRESOLVED.into())]);
        let reg = registry.lock().unwrap();
        assert!(reg.missing_command_warned.contains("judge"));
        assert_eq!(reg.missing_command_warned.len(), 1);
        assert!(!reg.config.locks_dir().join("pr-7").exists());
        assert!(reg.entries.is_empty() && !calls.exists() && !record.exists());
    }
    // Installing the command in user scope alone must let the step reach CI.
    let commands = profile.join("commands/loom");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("judge.md"), "# judge").unwrap();
    set_ci(dir.path(), "in_progress", 1);
    assert_eq!(
        SweepRegistry::spawn_step_unlocked(&registry, &request)
            .unwrap_err()
            .downcast::<StepRefusal>()
            .unwrap()
            .reason,
        CI_PENDING_REASON
    );
    assert!(registry.lock().unwrap().missing_command_warned.is_empty());
}

#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn claude_command_sources_and_fallback_on_production_step_spawn() {
    use crate::env_test_support::EnvGuard;
    use crate::sweep_registry::test_support::lease_order_dispatch_registry;
    let _env = EnvGuard::clear(&[
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "CLAUDE_CONFIG_DIR",
        "LOOM_PROMPT_PROFILE",
        "LOOM_SPAWN_CONTAINERIZED",
        "LOOM_SWEEP_CREDENTIAL_PROXY",
        "LOOM_CLAUDE_SEAT_ACTIVE",
        "LOOM_PRIVATE_LEASE_FD",
        "LOOM_SPAWN_NO_EXPORT",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "LOOM_TOKEN_NAME",
        "LOOM_RESUME_ACCOUNT",
        crate::session_exec::EXPECTED_CONTAINER_ENV,
        "CARGO_TARGET_DIR",
        crate::worktree_ops::cargo_target::provision::ENABLE_ENV,
        "LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES",
        "LOOM_STEP_SESSION_RESUME",
        crate::runtime_preference::ceiling::MAX_CONCURRENT_ENV,
    ]);
    let _pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let codex_profile = tempdir().unwrap();
    let _codex_lock = crate::tokens_pool::codex_home_env::lock();
    let _codex = EnvGuard::set("LOOM_CODEX_HOME", codex_profile.path());
    for (case, expected) in [
        ("project", Some("claude")),
        ("home", Some("claude")),
        ("override", Some("claude")),
        ("mixed-dot-account", Some("claude")),
        ("mixed-hyphen-account", Some("claude")),
        ("private-seat", Some("claude")),
        ("host-only-on-seat", None),
        ("seat-unmounted-sibling", None),
        ("seat-read-only-bind", Some("claude")),
        ("seat-image-command", Some("claude")),
        ("seat-image-inline", Some("claude")),
        ("seat-image-oversize", None),
        ("seat-relative-link", Some("claude")),
        ("seat-unmounted-project", None),
        ("seat-invalid-home", None),
        ("seat-invalid-posture", None),
        ("seat-exec-failed", None),
        ("inline", Some("claude")),
        ("resume", Some("claude")),
        ("oversize", None),
        ("dangling", None),
        ("ephemeral-host-only", None),
        ("ephemeral-project-link-outside", None),
        ("ephemeral-inline-link-outside", None),
        ("ephemeral-workspace-config", Some("claude")),
        ("ephemeral-cargo-config", Some("claude")),
        ("ephemeral-cargo-worktree", Some("claude")),
        ("ephemeral-cargo-shared-with-worktree", None),
        ("missing", None),
        ("fallback", Some("codex")),
        ("pinned", None),
        ("excluded-fallback", None),
        ("metered-claude", None),
    ] {
        let checkouts = tempdir().unwrap();
        let ws = tempfile::tempdir_in(checkouts.path()).unwrap();
        let home = tempdir().unwrap();
        let _home = EnvGuard::set("HOME", home.path());
        let per_worktree =
            matches!(case, "ephemeral-cargo-worktree" | "ephemeral-cargo-shared-with-worktree");
        let override_home = match case {
            "ephemeral-workspace-config" => ws.path().join("claude-config"),
            "ephemeral-cargo-worktree" => home.path().join("wt/issue-17411/config"),
            _ => home.path().join("config"),
        };
        let _override =
            (case != "home").then(|| EnvGuard::set("CLAUDE_CONFIG_DIR", &override_home));
        let _cargo_target = case.starts_with("ephemeral-cargo-").then(|| {
            std::fs::write(ws.path().join("Cargo.toml"), "[workspace]\n").unwrap();
            EnvGuard::set("CARGO_TARGET_DIR", home.path())
        });
        let reservations = home.path().join("backstop");
        let _leases =
            EnvGuard::set(crate::runtime_preference::ceiling::LEASE_DIR_ENV, &reservations);
        let seat_root = home.path().join("seats");
        let _seats = EnvGuard::set("LOOM_CLAUDE_SEAT_ROOT", &seat_root);
        let _containment = EnvGuard::set(
            "LOOM_SWEEP_CONTAINERIZED",
            if case.starts_with("ephemeral-") {
                "1"
            } else {
                "0"
            },
        );
        let _pin = (case == "pinned").then(|| EnvGuard::set("LOOM_RUNTIME_BUILDER", "claude"));
        let _small = matches!(case, "oversize" | "seat-image-oversize")
            .then(|| EnvGuard::set("LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES", "4"));
        let (mut reg, calls, record, _) = lease_order_dispatch_registry(ws.path(), &[]);
        let captain = (case == "pinned").then(|| {
            crate::fleet_dispatch::worker::reset_for_test();
            captain::granted()
        });
        let scripts = ws.path().join(".loom/scripts");
        std::fs::write(
            scripts.join("spawn-claude.sh"),
            r#"#!/bin/sh
printf '%s' "$LOOM_RUNTIME_PREFERENCE_MARKER" >preference.log
printf '%s' "${LOOM_CLAUDE_EXPECTED_CONTAINER_ID:-}" >seat-container.log
printf '%s %s\n' "$LOOM_RUNTIME" "${LOOM_RESUME_ACCOUNT:-none}" >>spawn-invocations.log
"#,
        )
        .unwrap();
        std::fs::copy(scripts.join("spawn-claude.sh"), scripts.join("spawn-codex.sh")).unwrap();
        if per_worktree {
            let spawn_worker = scripts.join("spawn-worker.sh");
            std::fs::copy(scripts.join("spawn-claude.sh"), &spawn_worker).unwrap();
            reg.config.spawn_bin = Some(spawn_worker);
        }
        std::fs::write(
            ws.path().join(".loom/runtimes/codex.json"),
            r#"{"runtime":"codex","capabilities":{"worktreeIsolation":"yes","mcp":"yes"}}"#,
        )
        .unwrap();
        let write = |p: PathBuf, value: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, value).unwrap();
        };
        let body = ws.path().join(".loom/roles/builder.md");
        let inline_from_image = matches!(case, "seat-image-inline" | "seat-image-oversize");
        if case == "ephemeral-inline-link-outside" {
            let outside = home.path().join("builder-body.md");
            write(outside.clone(), "Build $ARGUMENTS");
            std::os::unix::fs::symlink(outside, body).unwrap();
        } else if !inline_from_image {
            write(body, "Build $ARGUMENTS");
        }
        if case == "resume" {
            use crate::step_dispatch::session_ledger::{self, Ledger, SessionRecord};
            let id = uuid::Uuid::new_v4().to_string();
            write(override_home.join(format!("projects/test/{id}.jsonl")), "{}");
            let record = SessionRecord {
                item: 17411,
                role: StepRole::Builder,
                host: crate::host_identity::lease_host_identity(),
                runtime: "claude".into(),
                session_id: id,
                account: None,
                session_store: None,
                container: None,
                sandbox: None,
                ended_at: Utc::now(),
                context_size: 2,
            };
            session_ledger::save(
                ws.path(),
                &Ledger {
                    records: vec![record],
                },
            )
            .unwrap();
        }
        let project = reg.config.role_command_path(StepRole::Builder);
        let user = Path::new("commands/loom/builder.md");
        match case {
            "project" | "mixed-dot-account" | "mixed-hyphen-account" => {
                write(project, "project role")
            }
            "home" => write(home.path().join(".claude").join(user), "home role"),
            "override"
            | "host-only-on-seat"
            | "ephemeral-host-only"
            | "ephemeral-workspace-config"
            | "ephemeral-cargo-config"
            | "ephemeral-cargo-worktree"
            | "ephemeral-cargo-shared-with-worktree" => {
                write(override_home.join(user), "user role")
            }
            "ephemeral-project-link-outside" => {
                let outside = home.path().join("external-command.md");
                write(outside.clone(), "host role");
                std::os::unix::fs::symlink(outside, project).unwrap();
            }
            "seat-unmounted-project" => write(project, "project role"),
            "dangling" => {
                std::fs::create_dir_all(project.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink("missing.md", project).unwrap();
            }
            _ => {}
        }
        let is_seat =
            matches!(case, "private-seat" | "host-only-on-seat") || case.starts_with("seat-");
        let mixed_account = match case {
            "mixed-dot-account" => Some(".night"),
            "mixed-hyphen-account" => Some("-night"),
            _ => None,
        };
        let _mixed_pool = mixed_account.map(|name| {
            let pool = crate::write_scope_test_support::SharedTokenPool::one_account();
            std::fs::rename(
                pool.path().join("fake.token"),
                pool.path().join(format!("{name}.token")),
            )
            .unwrap();
            write(seat_root.join("different-account/.session-managed.json"), "{}");
            pool
        });
        let docker = home.path().join("docker");
        let container_id = "a".repeat(64);
        let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &docker);
        if is_seat {
            use crate::tokens_pool::claude_seat::CONTAINER_CLAUDE_HOME;
            use std::os::unix::fs::symlink;

            write(seat_root.join("fake/.session-managed.json"), "{}");
            let registered_home = seat_root.join("fake/home");
            std::fs::create_dir_all(&registered_home).unwrap();
            let mut mounts = vec![serde_json::json!({
                "Type":"bind", "Source": if case == "seat-invalid-home" {
                    home.path().canonicalize().unwrap()
                } else {
                    registered_home.canonicalize().unwrap()
                },
                "Destination": CONTAINER_CLAUDE_HOME, "RW":true
            })];
            if case != "seat-unmounted-project" {
                mounts.push(serde_json::json!({
                    "Type":"bind", "Source":ws.path(), "Destination":ws.path(), "RW":true
                }));
            }
            // Model the exec filesystem in a separate tree. Translate the
            // exec arguments to that tree and run the actual probe there.
            let filesystem = docker.with_extension("fs");
            let in_seat = |path: &Path| filesystem.join(path.strip_prefix("/").unwrap());
            let seat_home = in_seat(Path::new(CONTAINER_CLAUDE_HOME));
            let commands = seat_home.join("commands");
            std::fs::create_dir_all(&commands).unwrap();
            if case != "seat-unmounted-project" {
                let mounted = in_seat(ws.path());
                std::fs::create_dir_all(mounted.parent().unwrap()).unwrap();
                symlink(ws.path(), mounted).unwrap();
            }
            let library = checkouts.path().join("role-library");
            match case {
                "private-seat"
                | "seat-exec-failed"
                | "seat-invalid-home"
                | "seat-invalid-posture" => write(seat_home.join(user), "seat role"),
                "seat-unmounted-sibling" => {
                    write(library.join("builder.md"), "sibling role");
                    symlink(in_seat(&library), commands.join("loom")).unwrap();
                }
                "seat-read-only-bind" => {
                    write(library.join("builder.md"), "read-only role");
                    let child = in_seat(Path::new("/opt/loom-role-library"));
                    std::fs::create_dir_all(child.parent().unwrap()).unwrap();
                    symlink(&library, &child).unwrap();
                    symlink(child, commands.join("loom")).unwrap();
                    mounts.push(serde_json::json!({
                        "Type":"bind", "Source":library, "Destination":"/opt/loom-role-library", "RW":false
                    }));
                }
                "seat-image-command" => {
                    let child = in_seat(Path::new("/opt/loom-roles"));
                    write(child.join("builder.md"), "role supplied by the image");
                    symlink(child, commands.join("loom")).unwrap();
                }
                "seat-image-inline" | "seat-image-oversize" => {
                    let child = in_seat(Path::new("/opt/loom-roles/builder.md"));
                    write(child.clone(), "Build $ARGUMENTS");
                    let body = ws.path().join(".loom/roles/builder.md");
                    std::fs::create_dir_all(body.parent().unwrap()).unwrap();
                    symlink(child, body).unwrap();
                }
                "seat-relative-link" => {
                    let dir = ws.path().join("role-library");
                    write(dir.join("builder.md"), "workspace role");
                    let child = Path::new("../../../..").join(dir.strip_prefix("/").unwrap());
                    symlink(child, commands.join("loom")).unwrap();
                }
                _ => {}
            }
            let inspect = serde_json::json!([{
                "Id": container_id, "Image": "sha256:fixture",
                "State": {"Running":true},
                "Config":{"Image":"fixture/session", "Labels":{
                    "loom.session-runtime":"claude", "loom.containment":"claude-session",
                    "loom.session-posture":"container-boundary-v1"
                }},
                "HostConfig":{"Privileged":case == "seat-invalid-posture", "CapDrop":["ALL"],
                              "SecurityOpt":["no-new-privileges"]},
                "Mounts":mounts
            }]);
            write(docker.with_extension("inspect"), &inspect.to_string());
            write(docker.with_extension("id"), &container_id);
            if case == "seat-exec-failed" {
                write(docker.with_extension("fail"), "");
            }
            write(
                docker.clone(),
                r#"#!/bin/sh
if [ "$1" = inspect ]; then
    [ "$*" = "inspect --type container loom-claude-session-fake" ] || exit 1
    printf 'inspect\n' >>"$0.calls"
    exec cat "$0.inspect"
fi
[ "$1" = exec ] || exit 1
printf 'exec %s\n' "$2" >>"$0.calls"
[ "$2" = "$(cat "$0.id")" ] && [ "$3" = env ] && [ ! -e "$0.fail" ] || exit 1
shift 3
while [ "${1#*=}" != "$1" ]; do export "$1"; shift; done
[ "$1" = /bin/bash ] && [ "$2" = -c ] && [ "$4" = loom-role-probe ] || exit 1
export CLAUDE_CONFIG_DIR="$0.fs/home/loom/.claude"
export LOOM_DAEMON_BIN="$0.fs/no-native-expander"
unset LOOM_DAEMON_SELF_BIN
exec "$1" "$2" "$3" "$4" "$0.fs$5" "$0.fs$6" "$7" "$8"
"#,
            );
            std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let profile = if inline_from_image
            || matches!(case, "inline" | "oversize" | "ephemeral-inline-link-outside")
        {
            "minimal"
        } else {
            "stock"
        };
        write(
            scripts.join("lib/expand-role-prompt.sh"),
            include_str!("../../../../defaults/scripts/lib/expand-role-prompt.sh"),
        );
        let taps: &[&str] = match case {
            "fallback" | "pinned" | "excluded-fallback" => &["claude", "codex"],
            "metered-claude" => &["codex", "claude"],
            _ => &["claude"],
        };
        write_config(
            ws.path(),
            &serde_json::json!({
                "cargo":{"perWorktreeTargetDir":per_worktree},
                "autonomous":{"stepSessionResume":{"enabled":case == "resume"}},
                "fleetDispatch":{"enabled":captain.is_some(),"url":captain.as_ref().map(|s| s.url())},
                "runtimes":{
                    "rolePreference":{"builder":taps},
                    "promptProfile":profile,
                    "backstopCeiling":{"maxConcurrent":1,"appliesFrom":1}
                }
            })
            .to_string(),
        );
        let reg = Arc::new(Mutex::new(reg));
        let mut request = StepSpawnRequest::new(17411, StepRole::Builder);
        if matches!(case, "excluded-fallback" | "metered-claude") {
            request.exclude_runtimes.push("codex".into());
        }
        let (result, signals) = capture(|| SweepRegistry::spawn_step_unlocked(&reg, &request));
        if is_seat {
            let calls = std::fs::read_to_string(docker.with_extension("calls")).unwrap();
            if matches!(
                case,
                "seat-invalid-home" | "seat-invalid-posture" | "seat-unmounted-project"
            ) {
                assert_eq!(calls, "inspect\n", "{case}");
            } else {
                assert_eq!(calls, format!("inspect\nexec {container_id}\n"), "{case}");
            }
        }
        let span = signals
            .spans
            .iter()
            .find(|s| s.name.as_str() == "loom.dispatch.step")
            .unwrap()
            .clone()
            .bounded();
        if let Some(runtime) = expected {
            result.unwrap_or_else(|e| panic!("{case}: {e}"));
            let account = mixed_account.unwrap_or(if is_seat { "fake" } else { "none" });
            let invocation = assert_child_wrote(&record, runtime);
            assert_eq!(invocation, format!("{runtime} {account}\n"), "{case}");
            let expected_id = if is_seat { &container_id } else { "" };
            assert_eq!(
                std::fs::read_to_string(ws.path().join("seat-container.log")).unwrap(),
                expected_id,
                "{case}",
            );
            if mixed_account.is_some() {
                use crate::tokens_pool::select::{select_launch_seat, LaunchSeatRequest};
                let (_, pin) = invocation.trim_end().split_once(' ').unwrap();
                // The Rust launcher and stock spawn-claude 'tokens select'
                // both consume the pin through this exact-account selector.
                let selected = select_launch_seat(
                    ws.path(),
                    LaunchSeatRequest {
                        pin_account: Some(pin),
                        auto_unpin: true,
                        ..Default::default()
                    },
                )
                .unwrap_or_else(|error| panic!("{case}: {error}"));
                assert_eq!(selected.name, account, "{case}");
            }
            assert_eq!(span.attributes["loom.runtime"], runtime, "{case}");
            if case == "fallback" {
                let marker = std::fs::read_to_string(ws.path().join("preference.log")).unwrap();
                assert!(marker.contains("tap=codex") && marker.contains(UNRESOLVED), "{marker}");
            }
            assert_eq!(
                span.attributes
                    .get("loom.dispatch.claude_skip_reason")
                    .map(String::as_str),
                (case == "fallback").then_some(UNRESOLVED)
            );
            cancel_all(&mut reg.lock().unwrap());
        } else {
            let refusal = result.expect_err(case).downcast::<StepRefusal>().unwrap();
            assert_eq!(refusal.reason, UNRESOLVED, "{case}: {refusal}");
            assert_eq!(span.attributes["loom.dispatch.reason"], UNRESOLVED);
            assert!(!record.exists());
            assert!(!reg
                .lock()
                .unwrap()
                .config
                .locks_dir()
                .join("issue-17411")
                .exists());
            assert!(!std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .contains("issue edit"));
            assert_eq!(crate::runtime_preference::ceiling::live_count(&reservations).unwrap(), 0);
            crate::step_dispatch::step_end::record_refusal(
                ws.path(),
                &reg,
                &request,
                Some(&refusal),
                false,
            );
            let cooldowns = reg.lock().unwrap().step_cooldowns(Utc::now());
            assert_eq!(cooldowns.until(request.item, request.role), None);
            if let Some(captain) = captain {
                let returned = captain.wait_for(crate::fleet_dispatch::proto::REFUSE_PATH, 1);
                assert_eq!(returned.len(), 1);
                assert_eq!(returned[0]["assignment_id"], "a-12450");
                assert_eq!(returned[0]["reason"], UNRESOLVED);
            }
        }
    }
}

#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn a_granted_doctor_checks_the_fresh_command_even_with_a_resumable_session() {
    use crate::env_test_support::EnvGuard;
    use crate::step_dispatch::session_ledger::{self, Ledger, SessionRecord};
    use crate::sweep_registry::test_support::lease_order_dispatch_registry;

    let ws = tempdir().unwrap();
    let home = tempdir().unwrap();
    let _env = EnvGuard::set("CLAUDE_CONFIG_DIR", home.path())
        .and_set("LOOM_CLAUDE_SEAT_ROOT", Some(home.path().join("seats").as_os_str()))
        .and_set("LOOM_RUNTIME_DOCTOR", Some("claude".as_ref()))
        .and_set("LOOM_STEP_SESSION_RESUME", Some("1".as_ref()))
        .and_set("LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES", Some("2048".as_ref()));
    let _pool = crate::write_scope_test_support::SharedTokenPool::one_account();
    let (reg, calls, child_log, _) = lease_order_dispatch_registry(ws.path(), &[]);
    std::fs::write(
        ws.path().join(".loom/roles/doctor.json"),
        r#"{"runtimeRequirements":["worktreeIsolation"]}"#,
    )
    .unwrap();
    let mut request = StepSpawnRequest::new(17415, StepRole::Doctor);
    std::fs::write(ws.path().join(".loom/roles/doctor.md"), "Repair $ARGUMENTS").unwrap();
    let session_id = uuid::Uuid::new_v4().to_string();
    let projects = home.path().join("projects/test");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(projects.join(format!("{session_id}.jsonl")), "{}").unwrap();
    session_ledger::save(
        ws.path(),
        &Ledger {
            records: vec![SessionRecord {
                item: request.item,
                role: StepRole::Builder,
                host: crate::host_identity::lease_host_identity(),
                runtime: "claude".into(),
                session_id: session_id.clone(),
                account: None,
                session_store: None,
                container: None,
                sandbox: None,
                ended_at: Utc::now(),
                context_size: 2,
            }],
        },
    )
    .unwrap();
    let ordinary = SweepRegistry::resolve_step_launch(&reg.config, &request, None).unwrap();
    let resume = ordinary.command.resume.unwrap();
    assert_eq!(resume.session_id, session_id);
    assert!(resume.prompt.contains("Repair 17415"));

    request.cycle_grant = Some(crate::champion_hold::doctor_grant::Grant {
        head: "1".repeat(40),
        scope: "Repair the failing check. ".repeat(100),
        id: 7,
        by: "operator".into(),
        at: 2,
    });
    let scripts = ws.path().join(".loom/scripts/lib");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("expand-role-prompt.sh"), "# adapter supports role expansion")
        .unwrap();
    let pr_lock = reg.config.locks_dir().join("pr-17415");
    let registry = Arc::new(Mutex::new(reg));

    for profile in ["stock", "minimal"] {
        // Stock needs a slash command. Minimal needs one too if the grant's
        // scope pushes the expanded prompt beyond the adapter's argv budget.
        let _profile = EnvGuard::set("LOOM_PROMPT_PROFILE", profile);
        let refusal = SweepRegistry::spawn_step_unlocked(&registry, &request)
            .unwrap_err()
            .downcast::<StepRefusal>()
            .unwrap();
        assert_eq!(refusal.reason, UNRESOLVED, "{profile}: {refusal}");
        assert!(!pr_lock.exists() && !calls.exists() && !child_log.exists());
        assert!(registry.lock().unwrap().entries.is_empty());
    }

    let _profile = EnvGuard::set("LOOM_PROMPT_PROFILE", "minimal");
    request.cycle_grant.as_mut().unwrap().scope = "Repair the failing check.".into();
    let inline =
        SweepRegistry::resolve_step_launch(&registry.lock().unwrap().config, &request, None)
            .unwrap();
    assert_eq!(inline.runtime(), Some("claude"));
    assert!(inline.command.resume.is_none());
}

/// Champion's promote and merge steps share `champion.md`.
#[test]
fn champion_steps_resolve_the_same_command_file() {
    let dir = tempdir().unwrap();
    let config = SweepRegistryConfig::new(dir.path().to_path_buf());
    assert_eq!(
        config.role_command_path(StepRole::ChampionPromote),
        config.role_command_path(StepRole::ChampionMerge)
    );
    assert!(config.role_command_missing(StepRole::ChampionMerge));
}

// ---- #12133: the Builder claim is claim-then-verify and fails closed ------

const BUILDER_ITEM: u32 = 12133;
const PEER_LEASE: &str = "<!-- loom:lease host=peer-host sweep=sweep-peer -->";

fn builder_claim(reg: &mut SweepRegistry, sweep: &str) -> std::result::Result<(), StepRefusal> {
    // A Builder's claim is a label flip and a lease comment, not a
    // `lease pr claim` run (#12133).
    reg.pre_claim_builder_step(BUILDER_ITEM, sweep)
}

/// Make the fake `gh`'s `arm` (e.g. the comment read) exit 1 straight away.
fn break_gh_arm(ws: &Path, arm: &str) {
    let fake = ws.join("fake-gh.sh");
    let script = std::fs::read_to_string(&fake).unwrap();
    assert!(script.contains(arm), "harness arm changed shape");
    std::fs::write(&fake, script.replacen(arm, &format!("{arm}exit 1\n"), 1)).unwrap();
}

const COMMENT_READ_ARM: &str = "if [[ \"$1\" == \"api\" && \"$*\" == *\"/comments\"* ]]; then\n";
const COMMENT_WRITE_ARM: &str = "if [[ \"$1\" == \"issue\" && \"$2\" == \"comment\" ]]; then\n";
const COMMENT_EDIT_ARM: &str =
    "if [[ \"$1 $2 $3\" == \"api -X PATCH\" && \"$4\" == */issues/comments/* ]]; then\n";

// #18064: a Builder step releases its lease by editing it.
#[path = "builder_release_tests.rs"]
mod builder_release;

/// The one claimant, with no peer lease anywhere, spawns.
#[test]
#[serial]
fn a_sole_builder_claim_is_verified_and_proceeds() {
    let dir = tempdir().unwrap();
    let (mut reg, ..) =
        crate::sweep_registry::test_support::lease_order_dispatch_registry(dir.path(), &[]);
    assert_eq!(builder_claim(&mut reg, "step-builder-1-1"), Ok(()));
}

/// A peer's earlier live lease wins: the label flip alone no longer claims.
#[test]
#[serial]
fn a_builder_claim_behind_a_peer_lease_is_lost() {
    let dir = tempdir().unwrap();
    let (mut reg, ..) = crate::sweep_registry::test_support::lease_order_dispatch_registry(
        dir.path(),
        &[PEER_LEASE],
    );
    assert_eq!(
        builder_claim(&mut reg, "step-builder-1-1")
            .unwrap_err()
            .reason,
        "claim_lost"
    );
}

/// Two hosts racing one item on one forge comment list: exactly one claim.
#[test]
#[serial]
fn two_hosts_racing_one_item_claim_it_once() {
    use crate::sweep_registry::test_support::lease_order_dispatch_registry;
    let (dir_a, dir_b) = (tempdir().unwrap(), tempdir().unwrap());
    let (mut reg_a, _, _, store) = lease_order_dispatch_registry(dir_a.path(), &[]);
    let (mut reg_b, _, _, store_b) = lease_order_dispatch_registry(dir_b.path(), &[]);
    let fake_b = dir_b.path().join("fake-gh.sh");
    let script = std::fs::read_to_string(&fake_b).unwrap();
    std::fs::write(
        &fake_b,
        script.replace(&store_b.display().to_string(), &store.display().to_string()),
    )
    .unwrap();

    let results = [
        builder_claim(&mut reg_a, "step-builder-1-1"),
        builder_claim(&mut reg_b, "step-builder-1-2"),
    ];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
    assert_eq!(results[1].as_ref().unwrap_err().reason, "claim_lost");
}

/// An unreadable forge is not "no peer": the step is refused, not spawned.
#[test]
#[serial]
fn an_unreadable_lease_order_refuses_the_builder_claim() {
    let dir = tempdir().unwrap();
    let (mut reg, ..) =
        crate::sweep_registry::test_support::lease_order_dispatch_registry(dir.path(), &[]);
    break_gh_arm(dir.path(), COMMENT_READ_ARM);
    assert_eq!(
        builder_claim(&mut reg, "step-builder-1-1")
            .unwrap_err()
            .reason,
        "claim_unverified"
    );
}

/// A lease comment that cannot be written leaves no mutex: refused.
#[test]
#[serial]
fn an_unwritable_lease_comment_refuses_the_builder_claim() {
    let dir = tempdir().unwrap();
    let (mut reg, ..) =
        crate::sweep_registry::test_support::lease_order_dispatch_registry(dir.path(), &[]);
    break_gh_arm(dir.path(), COMMENT_WRITE_ARM);
    assert_eq!(
        builder_claim(&mut reg, "step-builder-1-1")
            .unwrap_err()
            .reason,
        "claim_unverified"
    );
}

/// The lease is written but never reads back (stale read): refused.
#[test]
#[serial]
fn a_lease_that_never_reads_back_refuses_the_builder_claim() {
    let dir = tempdir().unwrap();
    let (mut reg, _, _, store) =
        crate::sweep_registry::test_support::lease_order_dispatch_registry(dir.path(), &[]);
    std::fs::remove_file(&store).unwrap();
    std::fs::create_dir(&store).unwrap(); // appends fail; the read finds nothing
    assert_eq!(
        builder_claim(&mut reg, "step-builder-1-1")
            .unwrap_err()
            .reason,
        "claim_unverified"
    );
}

// ---- #12822: a refused Builder claim rolls back what it wrote -------------

/// The refusal's `loom.dispatch.claim_rollback` token.
fn rollback_of(refusal: &StepRefusal) -> Option<&'static str> {
    refusal.claim.as_deref().and_then(|c| c.rollback)
}

/// The fake forge's stored comment bodies (first lines).
fn stored_comments(store: &Path) -> String {
    std::fs::read_to_string(store).unwrap_or_default()
}

fn gh_edit_calls(ws: &Path) -> String {
    std::fs::read_to_string(ws.join("gh-invocations.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("issue edit"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Behind a peer's lease the step yields its own lease and leaves the peer's
/// lease and the label (the winner's claim) alone.
#[test]
#[serial]
fn a_claim_lost_builder_yields_its_own_lease_and_keeps_the_peers_label() {
    let dir = tempdir().unwrap();
    let (mut reg, _, _, store) = crate::sweep_registry::test_support::lease_order_dispatch_registry(
        dir.path(),
        &[PEER_LEASE],
    );
    let refusal = builder_claim(&mut reg, "step-builder-1-1").unwrap_err();
    assert_eq!(refusal.reason, "claim_lost");
    assert_eq!(rollback_of(&refusal), Some("lease_yielded"));
    let comments = stored_comments(&store);
    assert!(
        comments.contains("loom:lease-yield host=") && comments.contains("sweep=step-builder-1-1"),
        "{comments}"
    );
    assert!(comments.contains("earliest_sweep=sweep-peer"), "{comments}");
    assert!(comments.contains(PEER_LEASE), "the peer's lease is untouched: {comments}");
    assert!(
        !gh_edit_calls(dir.path()).contains("--remove-label loom:building"),
        "the winner's label stays: {}",
        gh_edit_calls(dir.path())
    );
}

/// An unreadable order yields the step's lease and, failing closed, leaves
/// the label.
#[test]
#[serial]
fn an_unverified_builder_claim_yields_its_lease_and_keeps_the_label() {
    let dir = tempdir().unwrap();
    let (mut reg, _, _, store) =
        crate::sweep_registry::test_support::lease_order_dispatch_registry(dir.path(), &[]);
    break_gh_arm(dir.path(), COMMENT_READ_ARM);
    let refusal = builder_claim(&mut reg, "step-builder-1-1").unwrap_err();
    assert_eq!(refusal.reason, "claim_unverified");
    assert_eq!(rollback_of(&refusal), Some("lease_yielded"));
    assert!(stored_comments(&store).contains("loom:lease-yield host="));
    assert!(!gh_edit_calls(dir.path()).contains("--remove-label loom:building"));
}

/// A lease that could not be written has nothing to yield; with no peer lease
/// live the label this step flipped is restored.
#[test]
#[serial]
fn an_unwritable_builder_lease_restores_the_label_when_no_peer_is_live() {
    let dir = tempdir().unwrap();
    let (mut reg, ..) =
        crate::sweep_registry::test_support::lease_order_dispatch_registry(dir.path(), &[]);
    break_gh_arm(dir.path(), COMMENT_WRITE_ARM);
    let refusal = builder_claim(&mut reg, "step-builder-1-1").unwrap_err();
    assert_eq!(refusal.reason, "claim_unverified");
    assert_eq!(rollback_of(&refusal), Some("label_restored"));
    assert!(gh_edit_calls(dir.path()).contains("--remove-label loom:building"));
}

/// The same unwritable lease behind a live peer lease keeps the label.
#[test]
#[serial]
fn an_unwritable_builder_lease_keeps_the_label_behind_a_peer() {
    let dir = tempdir().unwrap();
    let (mut reg, ..) = crate::sweep_registry::test_support::lease_order_dispatch_registry(
        dir.path(),
        &[PEER_LEASE],
    );
    break_gh_arm(dir.path(), COMMENT_WRITE_ARM);
    let refusal = builder_claim(&mut reg, "step-builder-1-1").unwrap_err();
    assert_eq!(rollback_of(&refusal), Some("none"));
    assert!(!gh_edit_calls(dir.path()).contains("--remove-label loom:building"));
}

/// A release that can neither edit the lease nor post the yield is recorded
/// `failed`; the refusal is still the original one.
#[test]
#[serial]
fn a_failed_rollback_still_returns_the_original_refusal() {
    let dir = tempdir().unwrap();
    let (mut reg, ..) = crate::sweep_registry::test_support::lease_order_dispatch_registry(
        dir.path(),
        &[PEER_LEASE],
    );
    // The lease write succeeds; the edit and the fallback yield both fail.
    break_gh_arm(dir.path(), COMMENT_EDIT_ARM);
    let fake = dir.path().join("fake-gh.sh");
    let script = std::fs::read_to_string(&fake).unwrap();
    std::fs::write(
        &fake,
        script.replacen(
            COMMENT_WRITE_ARM,
            &format!("{COMMENT_WRITE_ARM}if [[ \"$*\" == *lease-yield* ]]; then exit 1; fi\n"),
            1,
        ),
    )
    .unwrap();
    let refusal = builder_claim(&mut reg, "step-builder-1-1").unwrap_err();
    assert_eq!(refusal.reason, "claim_lost");
    assert_eq!(rollback_of(&refusal), Some("failed"));
}

// ---- #14482: a terminal Builder yields only its own issue lease -----------

mod builder_terminal_cleanup {
    use super::super::ended;
    use super::*;
    use crate::forge_check_claim::{self as guard, BranchLeg, ClaimEvidence};
    use crate::worktree_ops::gh::MergedBranchPrProbe;

    pub(super) const MINE: &str = "step-builder-12133-terminal";

    /// Extend the existing claim fixture with persisted labels and yield reads.
    /// The cleanup and admission readers consume the same forge state.
    pub(super) fn fixture(ws: &Path) -> (SweepRegistry, PathBuf) {
        let (reg, _, _, store) =
            crate::sweep_registry::test_support::lease_order_dispatch_registry(ws, &[]);
        std::fs::write(ws.join("labels.json"), r#"["loom:issue"]"#).unwrap();
        let fake = ws.join("fake-gh.sh");
        let script = std::fs::read_to_string(&fake).unwrap();
        let prefix = format!(
            r#"#!/usr/bin/env bash
labels='{root}/labels.json'
if [[ "$1 $2" == 'api graphql' && -f '{root}/open-pr' ]]; then
  echo '{{"data":{{"repository":{{"issue":{{"closedByPullRequestsReferences":{{"nodes":[{{"number":999,"state":"OPEN"}}]}}}}}}}}}}'
  exit 0
fi
if [[ "$1 $2" == 'issue edit' ]]; then
  printf '%s\n' "$*" >> '{root}/gh-invocations.log'
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --remove-label) shift; jq --arg l "$1" 'map(select(. != $l))' "$labels" > "$labels.next"; mv "$labels.next" "$labels" ;;
      --add-label) shift; jq --arg l "$1" '. + [$l] | unique' "$labels" > "$labels.next"; mv "$labels.next" "$labels" ;;
    esac
    shift
  done
  exit 0
fi
if [[ "$1 $2" == 'issue view' ]]; then
  [[ -f '{root}/unreadable' ]] && exit 1
  jq '{{state:"OPEN",url:"https://github.com/rjwalters/loom/issues/12133",body:"",labels:map({{name:.}})}}' "$labels"
  exit 0
fi
if [[ "$1" == api && "$*" == *closed_at* ]]; then
  [[ -f '{root}/unreadable' ]] && exit 1
  jq '{{state:"open",body:"",closed_at:null,labels:.}}' "$labels"
  exit 0
fi
if [[ "$1" == api && "$2" == */issues/12133 && "$*" == *'.pull_request != null'* ]]; then echo false; exit 0; fi
"#,
            root = ws.display(),
        );
        std::fs::write(fake, prefix + &script).unwrap();
        (reg, store)
    }

    /// The public check-claim verdict, using its real label/lease readers and
    /// the registry's linked-PR probe. This fixture has no merged PR or branch.
    pub(super) fn admission(reg: &SweepRegistry) -> guard::Verdict {
        let root = &reg.config.workspace_root;
        let gh = reg.resolved_gh();
        guard::decide(
            BUILDER_ITEM,
            &ClaimEvidence {
                open_pr: reg.probe_open_linked_pr(BUILDER_ITEM),
                merged_pr: Some(MergedBranchPrProbe::NoneMerged),
                labels: Some(guard::read_claim_labels(&gh, root, BUILDER_ITEM)),
                lease: Some(guard::read_freshest_live_lease(
                    &gh,
                    root,
                    BUILDER_ITEM,
                    Utc::now(),
                    15.0,
                )),
                branch: Some(BranchLeg::Absent),
            },
            false,
        )
    }

    pub(super) fn finish(reg: &mut SweepRegistry) {
        reg.release_dead_step(
            MINE,
            BUILDER_ITEM,
            StepRole::Builder,
            Utc::now(),
            StepEnd::Exited(Some(1)),
        );
    }

    fn released_peer_history(author: &str, host: &str, sweep: &str, renewed: bool) -> String {
        let now = Utc::now();
        let started = now - chrono::Duration::seconds(164);
        let terminal = now - chrono::Duration::seconds(56);
        let lease = serde_json::json!({
            "id": 1, "created_at": started, "updated_at": if renewed { now } else { started },
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": "<!-- loom:lease host=peer-host sweep=peer-old -->"
        });
        let release = serde_json::json!({
            "id": 2, "created_at": terminal, "updated_at": terminal,
            "user": {"login": author, "type": "Bot"},
            "body": format!("<!-- loom:lease-yield host={host} sweep={sweep} earliest_host=terminal earliest_sweep=terminal -->")
        });
        format!("{lease}\n{release}\n")
    }

    #[test]
    #[serial]
    fn a_builder_proceeds_after_another_hosts_terminal_yield() {
        let (peer, later) = (tempdir().unwrap(), tempdir().unwrap());
        let (_, shared_store) = fixture(peer.path());
        let (mut registry, later_store) = fixture(later.path());
        let history =
            released_peer_history("loom-fleet-dispatch[bot]", "peer-host", "peer-old", false);
        std::fs::write(&shared_store, &history).unwrap();
        let labels = peer.path().join("labels.json");
        let later_fake = later.path().join("fake-gh.sh");
        let script = std::fs::read_to_string(&later_fake)
            .unwrap()
            .replace(later_store.to_str().unwrap(), shared_store.to_str().unwrap())
            .replace(later.path().join("labels.json").to_str().unwrap(), labels.to_str().unwrap());
        std::fs::write(later_fake, script).unwrap();
        let result = builder_claim(&mut registry, MINE);
        let stored = stored_comments(&shared_store);
        assert!(result.is_ok(), "later claim refused: {result:?}; {stored}");
        let labels: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(labels).unwrap()).unwrap();
        assert_eq!(labels, ["loom:building"]);
        assert!(stored
            .contains(&format!("loom:lease host={} sweep={MINE}", registry.published_host_id())));
        assert!(!stored.contains(&format!(
            "loom:lease-yield host={} sweep={MINE}",
            registry.published_host_id()
        )));
    }

    #[test]
    #[serial]
    fn a_released_peer_appearing_during_confirmation_cannot_win_by_late_renewal() {
        let dir = tempdir().unwrap();
        let (mut registry, store) = fixture(dir.path());
        let history = dir.path().join("late-comments");
        std::fs::write(
            &history,
            released_peer_history("loom-fleet-dispatch[bot]", "peer-host", "peer-old", true),
        )
        .unwrap();
        let fake = dir.path().join("fake-gh.sh");
        let script = std::fs::read_to_string(&fake).unwrap().replacen(
            COMMENT_READ_ARM,
            &format!(
                "{COMMENT_READ_ARM}if [[ -f '{first}' && ! -f '{added}' ]]; then\n\
                 cat '{history}' >> '{store}'\n\
                 touch '{added}'\n\
                 fi\n\
                 touch '{first}'\n",
                first = dir.path().join("first-read").display(),
                added = dir.path().join("peer-added").display(),
                history = history.display(),
                store = store.display(),
            ),
            1,
        );
        std::fs::write(fake, script).unwrap();
        // Reserve the earlier IDs without exposing either peer marker.
        std::fs::write(&store, "{\"body\":\"\"}\n{\"body\":\"\"}\n").unwrap();
        assert!(builder_claim(&mut registry, MINE).is_ok());
        assert!(dir.path().join("peer-added").is_file(), "peer must appear in confirmation");
    }

    #[test]
    #[serial]
    fn an_untrusted_or_nonmatching_yield_cannot_exclude_a_live_peer() {
        for (author, host, sweep) in [
            ("untrusted[bot]", "peer-host", "peer-old"),
            ("loom-fleet-dispatch[bot]", "other-host", "peer-old"),
            ("loom-fleet-dispatch[bot]", "peer-host", "other-sweep"),
        ] {
            let dir = tempdir().unwrap();
            let (mut registry, store) = fixture(dir.path());
            std::fs::write(&store, released_peer_history(author, host, sweep, false)).unwrap();
            let refusal = builder_claim(&mut registry, MINE).unwrap_err();
            assert_eq!(refusal.reason, "claim_lost");
            assert!(stored_comments(&store).contains("earliest_sweep=peer-old"));
        }
    }

    #[test]
    #[serial]
    fn unverified_builder_claim_restores_label_behind_only_a_released_peer() {
        let dir = tempdir().unwrap();
        let (mut registry, store) = fixture(dir.path());
        std::fs::write(
            &store,
            released_peer_history("loom-fleet-dispatch[bot]", "peer-host", "peer-old", false),
        )
        .unwrap();
        break_gh_arm(dir.path(), COMMENT_WRITE_ARM);
        let refusal = builder_claim(&mut registry, MINE).unwrap_err();
        assert_eq!(refusal.reason, "claim_unverified");
        assert_eq!(rollback_of(&refusal), Some("label_restored"));
        assert_eq!(admission(&registry).code, guard::EX_SAFE_TO_CLAIM);
    }

    #[test]
    #[serial]
    fn terminal_builder_is_immediately_admissible_and_cleanup_is_idempotent() {
        let dir = tempdir().unwrap();
        let (mut reg, store) = fixture(dir.path());
        builder_claim(&mut reg, MINE).unwrap();
        assert_eq!(admission(&reg).stdout, "BUILDING");
        // Retain a real exited child, using the existing reaper fixture.
        let old_id = crate::sweep_registry::test_support::insert_clean_exit_running(
            &mut reg,
            BUILDER_ITEM,
            1,
        );
        let mut entry = reg.entries.remove(&old_id).unwrap();
        entry.sweep_id = MINE.into();
        entry.kind = SweepKind::Step {
            item: BUILDER_ITEM,
            role: StepRole::Builder,
        };
        entry.log_path = reg.compute_step_log_path(BUILDER_ITEM, StepRole::Builder);
        reg.entries.insert(MINE.into(), entry);
        let child = reg.children.remove(&old_id).unwrap();
        reg.children.insert(MINE.into(), child);
        assert_eq!(reg.reap_once(), 1);
        assert!(reg.entries[MINE].state.is_terminal());
        let verdict = admission(&reg);
        assert_eq!(verdict.code, guard::EX_SAFE_TO_CLAIM, "{verdict:?}");
        let comments = stored_comments(&store);
        assert!(comments
            .contains(&format!("loom:lease-yield host={} sweep={MINE}", reg.published_host_id())));
        finish(&mut reg);
        assert_eq!(stored_comments(&store), comments, "repeat cleanup posts no duplicate yield");
        assert_eq!(reg.reap_once(), 0);
        assert_eq!(admission(&reg).code, guard::EX_SAFE_TO_CLAIM);
    }

    #[test]
    #[serial]
    fn terminal_builder_reads_the_canonical_repo_without_ambient_routing() {
        use crate::forge_identity::{Placement, RouteDecision};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{install, seen, TestRouting};

        let dir = tempdir().unwrap();
        let (mut reg, store) = fixture(dir.path());
        // The router knows this checkout has a pool, but cannot derive its
        // reader route from ambient facts. The registry has the canonical repo.
        for args in [
            &["init", "--quiet"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/rjwalters/loom",
            ],
        ] {
            let out = crate::test_git_helpers::git_out(dir.path(), args);
            assert!(out.status.success());
        }
        builder_claim(&mut reg, MINE).unwrap();
        // The ordinary reaper restores the label before attempting the yield.
        reg.restore_step_claim(BUILDER_ITEM, StepRole::Builder, MINE, Utc::now())
            .unwrap();
        let before = admission(&reg);
        assert!(before.stdout.starts_with("LEASE_ALREADY_HELD "), "{before:?}");
        let reader = dir.path().join("reader");
        std::fs::create_dir(&reader).unwrap();
        {
            let _router = install(TestRouting {
                decision: RouteDecision::Reader {
                    dir: reader,
                    app_id: "fixture-reader".into(),
                    placement: Placement::Home,
                },
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Unresolved,
            })
            .with_program(&reg.resolved_gh());
            assert!(reg.read_order_lease_comments(BUILDER_ITEM).is_some());
            let yielded = reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited");
            let calls = seen();
            for op in ["guard.lease_comments", "guard.finished_builder_lease"] {
                let call = calls.iter().find(|call| call.op == op).unwrap();
                assert_eq!(call.route_slug.as_deref(), Some("rjwalters/loom"), "{call:?}");
                assert!(!call.shed, "{call:?}");
            }
            assert!(yielded, "{calls:?}");
        }
        assert!(stored_comments(&store)
            .contains(&format!("loom:lease-yield host={} sweep={MINE}", reg.published_host_id())));
        assert_eq!(admission(&reg).code, guard::EX_SAFE_TO_CLAIM);
    }

    #[test]
    #[serial]
    fn exhausted_reader_triggers_a_yield_for_the_confirmed_claim() {
        use crate::forge_identity::{ExhaustCause, RouteDecision};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{install, seen, TestRouting};

        let dir = tempdir().unwrap();
        let (mut reg, store) = fixture(dir.path());
        builder_claim(&mut reg, MINE).unwrap();
        reg.restore_step_claim(BUILDER_ITEM, StepRole::Builder, MINE, Utc::now())
            .unwrap();
        let log = dir.path().join("gh-invocations.log");
        let before = std::fs::read(&log).unwrap();
        {
            let _router = install(TestRouting {
                decision: RouteDecision::Exhausted {
                    until: std::time::SystemTime::now() + Duration::from_secs(60),
                    cause: ExhaustCause::Budget,
                },
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Unresolved,
            })
            .with_program(&reg.resolved_gh());
            assert!(reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited"));
            let calls = seen();
            let [call, fallback] = calls.as_slice() else {
                panic!("expected a shed read and a yield, got {calls:?}");
            };
            assert_eq!(fallback.op, "guard.step_lease_yield");
            assert!(!fallback.shed);
            assert_eq!(call.op, "guard.finished_builder_lease");
            assert_eq!(call.route_slug.as_deref(), Some("rjwalters/loom"));
            assert!(call.shed, "{call:?}");
        }
        let after = std::fs::read(&log).unwrap();
        assert!(after[before.len()..].starts_with(b"issue comment "));
        assert!(stored_comments(&store).contains("loom:lease-yield"));
        assert_eq!(admission(&reg).code, guard::EX_SAFE_TO_CLAIM);
    }

    #[test]
    #[serial]
    fn unresolved_terminal_builder_repo_never_reads_or_yields_a_lease() {
        let dir = tempdir().unwrap();
        let (reg, store) = fixture(dir.path());
        break_gh_arm(dir.path(), "if [[ \"$1\" == \"repo\" && \"$2\" == \"view\" ]]; then\n");

        assert!(!reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited"));

        let calls = std::fs::read_to_string(dir.path().join("gh-invocations.log")).unwrap();
        assert!(calls.starts_with("repo view "), "{calls}");
        assert!(!calls.contains("/comments"), "{calls}");
        assert!(stored_comments(&store).is_empty());
    }

    #[test]
    #[serial]
    fn won_builder_claim_spawn_failure_yields_its_lease() {
        let dir = tempdir().unwrap();
        let (mut reg, _) = fixture(dir.path());
        builder_claim(&mut reg, MINE).unwrap();
        reg.unwind_step_claim(BUILDER_ITEM, StepRole::Builder, MINE, true);
        let verdict = admission(&reg);
        assert_eq!(verdict.code, guard::EX_SAFE_TO_CLAIM, "{verdict:?}");
    }

    #[test]
    #[serial]
    fn terminal_builder_never_yields_a_newer_peer_lease() {
        let dir = tempdir().unwrap();
        let (mut reg, store) = fixture(dir.path());
        builder_claim(&mut reg, MINE).unwrap();
        let original = stored_comments(&store);
        let peer = original
            .lines()
            .next()
            .unwrap()
            .replace(MINE, "new-peer")
            .replace(&reg.published_host_id(), "peer-host")
            .replace("\"id\":1,", "\"id\":2,");
        std::fs::write(&store, format!("{original}{peer}\n")).unwrap();
        finish(&mut reg);
        let verdict = admission(&reg);
        assert_eq!(verdict.code, 0, "{verdict:?}");
        assert!(verdict.stdout.ends_with(" new-peer"), "{verdict:?}");
        assert!(!stored_comments(&store).contains("lease-yield host=peer-host sweep=new-peer"));
    }

    #[test]
    #[serial]
    fn failed_terminal_yield_keeps_the_fresh_lease_effective() {
        let dir = tempdir().unwrap();
        let (mut reg, store) = fixture(dir.path());
        builder_claim(&mut reg, MINE).unwrap();
        break_gh_arm(dir.path(), COMMENT_EDIT_ARM);
        break_gh_arm(dir.path(), COMMENT_WRITE_ARM);
        finish(&mut reg);
        let verdict = admission(&reg);
        assert_eq!(verdict.code, 0, "{verdict:?}");
        assert!(verdict.stdout.ends_with(MINE), "{verdict:?}");
        assert!(!stored_comments(&store).contains("loom:lease-yield"));
        let calls = std::fs::read_to_string(dir.path().join("gh-invocations.log")).unwrap();
        assert!(
            calls
                .lines()
                .any(|l| l.starts_with("issue comment") && l.contains("loom:lease-yield")),
            "the failed write was attempted"
        );
        assert!(
            !reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited"),
            "the failed yield is reported, not treated as success"
        );
    }

    #[test]
    #[serial]
    fn confirmed_claim_falls_back_on_a_failed_or_incomplete_listing() {
        for failure in ["exit 1", "exit 0"] {
            let dir = tempdir().unwrap();
            let (mut reg, store) = fixture(dir.path());
            builder_claim(&mut reg, MINE).unwrap();
            let fake = dir.path().join("fake-gh.sh");
            let script = std::fs::read_to_string(&fake).unwrap();
            std::fs::write(
                &fake,
                script.replacen(COMMENT_READ_ARM, &format!("{COMMENT_READ_ARM}{failure}\n"), 1),
            )
            .unwrap();

            finish(&mut reg);

            let comments = stored_comments(&store);
            assert_eq!(comments.lines().count(), 2, "{failure}: {comments}");
            assert!(comments.contains(&format!(
                "loom:lease-yield host={} sweep={MINE}",
                reg.published_host_id()
            )));
            std::fs::write(&fake, script).unwrap();
            assert_eq!(admission(&reg).code, guard::EX_SAFE_TO_CLAIM);
            finish(&mut reg);
            assert_eq!(stored_comments(&store), comments);
        }
    }

    #[test]
    #[serial]
    fn missing_lease_without_a_confirmed_claim_does_not_create_a_yield() {
        let dir = tempdir().unwrap();
        let (reg, store) = fixture(dir.path());
        assert!(reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited"));
        assert!(stored_comments(&store).is_empty());
        break_gh_arm(dir.path(), COMMENT_READ_ARM);
        assert!(!reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited"));
        assert!(stored_comments(&store).is_empty());
    }

    #[test]
    #[serial]
    fn an_untrusted_yield_does_not_suppress_terminal_cleanup() {
        let dir = tempdir().unwrap();
        let (mut reg, store) = fixture(dir.path());
        builder_claim(&mut reg, MINE).unwrap();
        let original = stored_comments(&store);
        let mut forged: serde_json::Value =
            serde_json::from_str(original.lines().next().unwrap()).unwrap();
        forged["id"] = 2.into();
        forged["user"] = serde_json::json!({"login":"outsider", "type":"User"});
        forged["body"] =
            format!("<!-- loom:lease-yield host={} sweep={MINE} -->", reg.published_host_id())
                .into();
        std::fs::write(&store, format!("{original}{forged}\n")).unwrap();
        finish(&mut reg);
        assert_eq!(stored_comments(&store).matches("loom:lease-yield").count(), 2);
        assert_eq!(admission(&reg).code, guard::EX_SAFE_TO_CLAIM);
    }

    #[test]
    #[serial]
    fn terminal_cleanup_preserves_open_pr_hold_and_unreadable_vetoes() {
        for (veto, spawn_failed) in ["open-pr", "loom:frozen", "loom:operator", "unreadable"]
            .into_iter()
            .flat_map(|veto| [(veto, false), (veto, true)])
        {
            let dir = tempdir().unwrap();
            let (mut reg, _) = fixture(dir.path());
            builder_claim(&mut reg, MINE).unwrap();
            match veto {
                "open-pr" => std::fs::write(dir.path().join("open-pr"), "").unwrap(),
                "unreadable" => std::fs::write(dir.path().join("unreadable"), "").unwrap(),
                label => std::fs::write(
                    dir.path().join("labels.json"),
                    format!(r#"["loom:building","{label}"]"#),
                )
                .unwrap(),
            }
            if spawn_failed {
                reg.unwind_step_claim(BUILDER_ITEM, StepRole::Builder, MINE, true);
            } else {
                finish(&mut reg);
            }
            let labels = std::fs::read_to_string(dir.path().join("labels.json")).unwrap();
            assert!(!labels.contains("loom:issue"), "{veto}: {labels}");
            assert_ne!(admission(&reg).code, guard::EX_SAFE_TO_CLAIM, "{veto}");
        }
    }

    /// The issue worktree on `feature/issue-N`, its one commit pushed.
    fn pushed_worktree(ws: &Path) -> (PathBuf, String) {
        use crate::test_git_helpers as git;

        let branch = format!("feature/issue-{BUILDER_ITEM}");
        let worktree = ws
            .join(".loom")
            .join("worktrees")
            .join(format!("issue-{BUILDER_ITEM}"));
        std::fs::create_dir_all(&worktree).unwrap();
        let run = |args: &[&str]| git::run(&worktree, args);
        run(&["init", "-q", "-b", "main"]);
        git::configure(&worktree);
        git::commit_file(&worktree, "README.md", "base\n", "chore: base");
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        run(&["checkout", "-q", "-b", &branch]);
        git::commit_file(&worktree, "lib.rs", "work\n", "refactor(x): build the selectors");
        run(&[
            "update-ref",
            &format!("refs/remotes/origin/{branch}"),
            "HEAD",
        ]);
        (worktree, branch)
    }

    /// The repo's `create-pr.sh`, replaced by a stand-in that runs `body`.
    fn fake_create_pr(ws: &Path, body: &str) {
        let script = ws.join(".loom").join("scripts").join("create-pr.sh");
        std::fs::write(&script, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    /// A registry over a workspace whose issue worktree holds the pushed,
    /// PR-less branch and whose issue still carries the Builder's claim.
    fn claimed_pushed(ws: &Path) -> SweepRegistry {
        let (reg, _) = fixture(ws);
        std::fs::write(ws.join("labels.json"), r#"["loom:building"]"#).unwrap();
        pushed_worktree(ws);
        reg
    }

    /// A Builder step's clean exit, through the terminal path; what its end
    /// queued for the ledger.
    fn clean_exit(reg: &mut SweepRegistry, ws: &Path) -> ended::EndedStep {
        reg.release_dead_step(
            MINE,
            BUILDER_ITEM,
            StepRole::Builder,
            Utc::now(),
            StepEnd::Exited(Some(0)),
        );
        let queued = ended::take(ws);
        let [step] = queued.as_slice() else {
            panic!("the step's end is queued for the ledger: {queued:?}")
        };
        step.clone()
    }

    fn labels(ws: &Path) -> String {
        std::fs::read_to_string(ws.join("labels.json")).unwrap()
    }

    /// #17036: a Builder that pushed its branch and exited 0 with no PR. The
    /// daemon opens the PR from that branch before the claim is released, so
    /// the release holds `loom:building` for it as for a PR the session
    /// opened itself, and the step's end carries the recovery to the ledger.
    #[test]
    #[serial]
    fn a_pushed_branch_with_no_pr_is_adopted_before_the_claim_is_released() {
        let dir = tempdir().unwrap();
        let mut reg = claimed_pushed(dir.path());
        let branch = format!("feature/issue-{BUILDER_ITEM}");
        // The adopt path answers with PR 999, and the closes graph says so
        // from here on.
        let argv = dir.path().join("create-pr-argv.txt");
        fake_create_pr(
            dir.path(),
            &format!(
                "printf 'arg=%s\\n' \"$@\" > '{}'\ntouch '{}'\n\
                 echo https://github.com/rjwalters/loom/pull/999",
                argv.display(),
                dir.path().join("open-pr").display()
            ),
        );

        let step = clean_exit(&mut reg, dir.path());

        assert_eq!(
            step.attempt.pr_recovery,
            Some(PrRecovery::Opened(999)),
            "a PR for the pushed branch exists afterwards"
        );
        let recorded = std::fs::read_to_string(&argv).unwrap();
        assert!(recorded.contains(&format!("arg=--head\narg={branch}\n")), "{recorded}");
        assert!(
            recorded.contains("arg=refactor(x): build the selectors\n"),
            "the branch's own commit is the title: {recorded}"
        );
        // The release read the item as "PR open": the claim stays held.
        assert_eq!(labels(dir.path()), r#"["loom:building"]"#);
        assert!(
            gh_edit_calls(dir.path()).is_empty(),
            "no label was written: {}",
            gh_edit_calls(dir.path())
        );
    }

    /// #17036: the adopt path's exit 0 is its word that a PR exists for the
    /// branch. When its stdout names none, the forge is asked which.
    #[test]
    #[serial]
    fn an_adopt_path_that_names_no_pr_is_believed_through_the_forge() {
        let dir = tempdir().unwrap();
        let mut reg = claimed_pushed(dir.path());
        fake_create_pr(
            dir.path(),
            &format!("touch '{}'\nexit 0", dir.path().join("open-pr").display()),
        );

        let step = clean_exit(&mut reg, dir.path());

        assert_eq!(
            step.attempt.pr_recovery,
            Some(PrRecovery::Opened(999)),
            "the forge holds the PR the adopt path opened"
        );
        assert_eq!(labels(dir.path()), r#"["loom:building"]"#);
    }

    /// #17036: when the adopt path refuses, the branch stays out of review
    /// and the step ends as it would have — the claim goes back to the
    /// queue — with the refusal carried to the ledger.
    #[test]
    #[serial]
    fn a_refused_recovery_releases_the_claim_and_carries_the_refusal() {
        let dir = tempdir().unwrap();
        let mut reg = claimed_pushed(dir.path());
        fake_create_pr(dir.path(), "echo 'HEAD has no passing pre-PR gate receipt' >&2\nexit 7");

        let step = clean_exit(&mut reg, dir.path());

        assert_eq!(step.attempt.pr_recovery, Some(PrRecovery::Refused));
        let labels = labels(dir.path());
        assert!(labels.contains("loom:issue") && !labels.contains("loom:building"), "{labels}");
    }
}

// ---- #12450: the captain's claim ------------------------------------------

mod captain {
    use super::*;
    use crate::fleet_dispatch::proto::{CLAIM_PATH, REFUSE_PATH, RELEASE_PATH};
    use crate::fleet_dispatch::test_server::TestServer;
    use serde_json::json;

    fn enable(root: &Path, url: &str) {
        write_config(root, &json!({"fleetDispatch": {"enabled": true, "url": url}}).to_string());
    }

    fn server(claim: serde_json::Value) -> TestServer {
        TestServer::start(move |path, _| {
            if path == CLAIM_PATH {
                (200, claim.clone())
            } else {
                (200, json!({"server_epoch": "e1"}))
            }
        })
    }

    fn held() -> TestServer {
        server(json!({"server_epoch":"e1","granted":false,"reason":"held","held_by":"peer",
            "retry_after_s":30}))
    }

    pub(super) fn granted() -> TestServer {
        server(json!({"server_epoch":"e1","granted":true,"assignment_id":"a-12450","ttl_s":1200}))
    }

    /// A non-hermetic Builder registry whose fake `gh` logs every call.
    fn forge_registry(ws: &Path, leases: &[&str]) -> (SweepRegistry, PathBuf) {
        let (reg, gh_log, ..) =
            crate::sweep_registry::test_support::lease_order_dispatch_registry(ws, leases);
        let commands = ws.join(".claude").join("commands").join("loom");
        std::fs::write(commands.join("builder.md"), "# builder").unwrap();
        (reg, gh_log)
    }

    fn gh_calls(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    /// A refused claim is a pass with ZERO forge calls: no landed check, no
    /// label flip, no lease comment, no lock left behind.
    #[test]
    #[serial]
    fn a_captain_refusal_makes_no_forge_call() {
        crate::fleet_dispatch::worker::reset_for_test();
        let dir = tempdir().unwrap();
        let (reg, gh_log) = forge_registry(dir.path(), &[]);
        let server = held();
        enable(dir.path(), &server.url());
        let request = StepSpawnRequest::new(BUILDER_ITEM, StepRole::Builder);
        let registry = Arc::new(Mutex::new(reg));
        let (result, signals) = capture(|| SweepRegistry::spawn_step_unlocked(&registry, &request));
        let refusal = result.unwrap_err().downcast::<StepRefusal>().unwrap();
        assert_eq!(refusal.reason, "captain_held");
        assert_eq!(gh_calls(&gh_log), "", "a refusal makes no forge call");
        {
            let reg = registry.lock().unwrap();
            assert!(reg.entries.is_empty());
            assert!(!reg
                .config
                .locks_dir()
                .join(format!("issue-{BUILDER_ITEM}"))
                .exists());
        }
        assert_eq!(
            step_span_reason(&signals.spans),
            vec![("refused".into(), "captain_held".into())]
        );
        assert_eq!(server.requests_to(CLAIM_PATH).len(), 1);

        assert!(server.requests_to(REFUSE_PATH).is_empty(), "nothing was granted to give back");
    }

    /// A grant runs today's path unchanged: the forge is asked as before.
    /// A refusal further on gives the grant back with its own reason, and
    /// names the assignment on the step span.
    #[test]
    #[serial]
    fn a_grant_runs_todays_path_and_a_later_refusal_gives_it_back() {
        crate::fleet_dispatch::worker::reset_for_test();
        let dir = tempdir().unwrap();
        // A peer's earlier lease: today's forge claim loses the race.
        let (reg, gh_log) = forge_registry(dir.path(), &[PEER_LEASE]);
        // A per-repo credential pool, so the launch resolves on any host and
        // the step reaches the forge pre-claim (without one, a host with no
        // pool is refused `no_token_pool` before the claim is ever made).
        crate::sweep_registry::test_support::seed_token_pool(dir.path(), "agent-1");
        let server = granted();
        enable(dir.path(), &server.url());
        let request = StepSpawnRequest::new(BUILDER_ITEM, StepRole::Builder);
        let registry = Arc::new(Mutex::new(reg));
        let (result, signals) = capture(|| SweepRegistry::spawn_step_unlocked(&registry, &request));
        let refusal = result.unwrap_err().downcast::<StepRefusal>().unwrap();
        assert_ne!(gh_calls(&gh_log), "", "a grant runs the forge path");
        assert_eq!(refusal.assignment_id.as_deref(), Some("a-12450"));
        let refused = server.wait_for(REFUSE_PATH, 1);
        assert_eq!(refused.len(), 1, "{:?}", server.requests());
        assert_eq!(refused[0]["assignment_id"], "a-12450");
        // The peer's lease wins the forge order: the literal token, so a
        // refusal that gave the grant back under some other reason fails.
        assert_eq!(refusal.reason, "claim_lost");
        assert_eq!(refused[0]["reason"], "claim_lost");
        let span = signals
            .spans
            .iter()
            .find(|s| s.name.as_str() == "loom.dispatch.step")
            .unwrap();
        assert_eq!(span.attributes["loom.assignment.id"], "a-12450");
    }

    #[test]
    #[serial]
    fn a_refused_relaunch_returns_its_local_wait_to_the_captain() {
        use crate::step_dispatch::step_end::record_refusal;
        crate::fleet_dispatch::worker::reset_for_test();
        let dir = tempdir().unwrap();
        let (mut reg, record) = fixture_registry(dir.path());
        let request = StepSpawnRequest::new(7, StepRole::Curator);
        reg.step_ledger.arm_rate_limit_retry(
            request.item,
            request.role,
            Some("claude"),
            &crate::sweep_registry::step_spawn::ended::RateLimitCooldown {
                key: "seat".into(),
                resets_at: Some(0),
            },
            Utc::now(),
        );
        crate::sweep_registry::test_support::write_lock_owner(
            &reg,
            request.item,
            "sweep-issue-7-1",
            std::process::id(),
        );
        let server = granted();
        enable(dir.path(), &server.url());
        let registry = Arc::new(Mutex::new(reg));
        let refused = SweepRegistry::spawn_step_with_refusal(
            &registry,
            &request,
            &mut StepSpawnTimings::default(),
            false,
            None,
            |r| record_refusal(dir.path(), &registry, &request, r, false),
        )
        .unwrap_err()
        .downcast::<StepRefusal>()
        .unwrap();
        assert_eq!(refused.reason, "claimed");
        assert!(!record.exists());
        let requests = server.wait_for(REFUSE_PATH, 1);
        assert_eq!(requests[0]["reason"], "claimed");
        assert!((590..=600).contains(&requests[0]["relaunch_in_s"].as_u64().unwrap()));
    }

    /// A granted step that spawns carries the assignment on its span and
    /// releases it at its end.
    #[test]
    #[serial]
    fn a_granted_step_names_its_assignment_and_releases_it() {
        crate::fleet_dispatch::worker::reset_for_test();
        let dir = tempdir().unwrap();
        let (reg, _) = fixture_registry(dir.path());
        let server = granted();
        enable(dir.path(), &server.url());
        let registry = Arc::new(Mutex::new(reg));
        let (outcome, signals) = capture(|| {
            SweepRegistry::spawn_step_unlocked(
                &registry,
                &StepSpawnRequest::new(9_450, StepRole::Judge),
            )
        });
        let outcome = outcome.unwrap();
        let span = signals
            .spans
            .iter()
            .find(|s| s.name.as_str() == "loom.dispatch.step")
            .unwrap();
        assert_eq!(span.attributes["loom.dispatch.admission_result"], "spawned");
        assert_eq!(span.attributes["loom.assignment.id"], "a-12450");
        let mut reg = registry.lock().unwrap();
        let _ = reg.end_step(
            &outcome.sweep_id,
            9_450,
            StepRole::Judge,
            Utc::now(),
            StepEnd::Exited(Some(0)),
            None,
        );
        let released = server.wait_for(RELEASE_PATH, 1);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0]["assignment_id"], "a-12450");
        assert_eq!(released[0]["outcome"], "failed", "no outcome line reads as failed");
        cancel_all(&mut reg);
    }

    /// #14506: the sandbox refusal `end_step` reads off the step's own
    /// terminal record (#14455) reaches the captain as its own outcome — not
    /// as the `fast_fail` the same step was told before, which charged the
    /// item for the seat's fault on the fleet-wide streak. The step is a fast
    /// Builder failure in every other respect: no outcome line, well inside
    /// the fast-fail window.
    #[test]
    #[serial]
    fn a_sandbox_unavailable_step_releases_its_own_outcome_to_the_captain() {
        use crate::fleet_dispatch::table::SANDBOX_UNAVAILABLE_OUTCOME;
        use crate::step_dispatch::outcome_ledger::SANDBOX_UNAVAILABLE;
        crate::fleet_dispatch::worker::reset_for_test();
        let dir = tempdir().unwrap();
        let (reg, _) = fixture_registry(dir.path());
        let server = granted();
        enable(dir.path(), &server.url());
        const ITEM: u32 = 9_454;
        let registry = Arc::new(Mutex::new(reg));
        let (outcome, _) = capture(|| {
            SweepRegistry::spawn_step_unlocked(
                &registry,
                &StepSpawnRequest::new(ITEM, StepRole::Builder),
            )
        });
        let mut reg = registry.lock().unwrap();
        let outcome = outcome.unwrap();
        let sweep_id = outcome.sweep_id.to_string();
        // The adapter's terminal record, in this dispatch's own section of
        // the step's log: the sandbox refused every tool call.
        let log = &outcome.log_path;
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            log,
            format!(
                "==== loom-daemon dispatch: t sweep_id={sweep_id} item={ITEM} step=builder ====\n\
                 # LOOM_TERMINAL_RESULT v=2 provider=codex account=agent-1 \
                 category=SANDBOX_UNAVAILABLE exit_code=0 model=none\n"
            ),
        )
        .unwrap();
        let line = reg
            .end_step(
                &sweep_id,
                ITEM,
                StepRole::Builder,
                Utc::now(),
                StepEnd::Exited(Some(0)),
                None,
            )
            .expect("the synthetic outcome line");
        assert_eq!(line.class, StepOutcomeClass::Failed);
        assert_eq!(line.reason, SANDBOX_UNAVAILABLE);
        let released = server.wait_for(RELEASE_PATH, 1);
        assert_eq!(released.len(), 1, "{:?}", server.requests());
        assert_eq!(released[0]["assignment_id"], "a-12450");
        assert_eq!(released[0]["outcome"], SANDBOX_UNAVAILABLE_OUTCOME);
        cancel_all(&mut reg);
    }

    /// #12493: the flag set only in the daemon workspace's host-local tier
    /// reaches a step whose registry is another repo: the step asks the
    /// captain, and carries the grant. With the host tier off, nothing asks.
    #[test]
    #[serial]
    fn the_host_tier_flag_reaches_a_step_in_another_repo() {
        crate::fleet_dispatch::worker::reset_for_test();
        let (host, dir) = (tempdir().unwrap(), tempdir().unwrap());
        let (reg, _) = fixture_registry(dir.path());
        let server = granted();
        let local = host.path().join(crate::config_resolver::LOCAL_CONFIG_REL);
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(
            &local,
            json!({"fleetDispatch": {"enabled": true, "url": server.url()}}).to_string(),
        )
        .unwrap();
        let registry = Arc::new(Mutex::new(reg));
        crate::fleet_dispatch::worker::set_host_root(host.path());
        let (outcome, signals) = capture(|| {
            SweepRegistry::spawn_step_unlocked(
                &registry,
                &StepSpawnRequest::new(9_452, StepRole::Judge),
            )
        });
        outcome.unwrap();
        let claims = server.requests_to(CLAIM_PATH);
        assert_eq!(claims.len(), 1, "the host's flag must reach this repo's claim");
        assert_eq!(claims[0]["item"], 9_452);
        let span = signals
            .spans
            .iter()
            .find(|s| s.name.as_str() == "loom.dispatch.step")
            .unwrap();
        assert_eq!(span.attributes["loom.assignment.id"], "a-12450");
        cancel_all_shared(&registry);

        std::fs::write(
            &local,
            json!({"fleetDispatch": {"enabled": false, "url": server.url()}}).to_string(),
        )
        .unwrap();
        let (outcome, _) = capture(|| {
            SweepRegistry::spawn_step_unlocked(
                &registry,
                &StepSpawnRequest::new(9_453, StepRole::Judge),
            )
        });
        outcome.unwrap();
        assert_eq!(server.requests_to(CLAIM_PATH).len(), 1, "host tier off: no new claim");
        cancel_all_shared(&registry);
        crate::fleet_dispatch::worker::reset_for_test();
    }

    /// With the flag off the step spawns exactly as before: no server call.
    #[test]
    #[serial]
    fn with_the_flag_off_the_server_is_never_asked() {
        crate::fleet_dispatch::worker::reset_for_test();
        let dir = tempdir().unwrap();
        let (reg, _) = fixture_registry(dir.path());
        let server = held();
        write_config(
            dir.path(),
            &json!({"fleetDispatch": {"enabled": false, "url": server.url()}}).to_string(),
        );
        let registry = Arc::new(Mutex::new(reg));
        let (outcome, signals) = capture(|| {
            SweepRegistry::spawn_step_unlocked(
                &registry,
                &StepSpawnRequest::new(9_451, StepRole::Judge),
            )
        });
        outcome.unwrap();
        assert!(server.requests().is_empty());
        let span = signals
            .spans
            .iter()
            .find(|s| s.name.as_str() == "loom.dispatch.step")
            .unwrap();
        assert!(!span.attributes.contains_key("loom.assignment.id"));
        cancel_all_shared(&registry);
    }
}

#[test]
fn the_late_seat_busy_release_requires_the_matching_exit_and_outcome() {
    use super::capture::seat_busy_exit_reason;
    use crate::session_exec::refusal::{REFUSAL_EXIT_CODE, SEAT_BUSY_REASON};

    let busy =
        parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=7 class=refused reason=seat_busy");
    let refused = StepEnd::Exited(Some(REFUSAL_EXIT_CODE));
    let classified = |role, item, end| seat_busy_exit_reason(role, item, end, busy.as_ref());
    assert_eq!(classified(StepRole::Judge, 7, refused), Some(SEAT_BUSY_REASON));
    assert_eq!(classified(StepRole::Judge, 7, StepEnd::Exited(Some(1))), None);
    assert_eq!(classified(StepRole::Judge, 7, StepEnd::TimedOut), None);
    assert_eq!(classified(StepRole::Judge, 8, refused), None);
    assert_eq!(classified(StepRole::Curator, 7, refused), None);
}

/// #12551: a step that ended waiting on CI releases as `ci_wait`, not `noop`.
#[test]
fn a_ci_pending_noop_line_releases_as_ci_wait() {
    let rel = |l: &str| release_class_of_line(&parse_outcome_line(l).unwrap());
    let line = |class: &str, reason: &str| {
        format!("LOOM_STEP_OUTCOME role=judge target=7 class={class} reason={reason}")
    };
    assert_eq!(rel(&line("noop", "ci_pending")), "ci_wait");
    assert_eq!(rel(&line("noop", "already_judged")), "noop");
    assert_eq!(rel(&line("verdict", "approved")), "verdict");
    assert_eq!(rel(&line("failed", "ci_pending")), "failed");
}

/// #13500: the Judge writes `reason=ci-pending`, the spelling of its own
/// `lease pr release --skip-reason`. The parser folds `-` to `_`, so the
/// line is the contract's `ci_pending` and releases as `ci_wait`, not as a
/// `noop` that climbs the captain's 30 m / 2 h / 6 h / 24 h ladder.
#[test]
fn a_hyphenated_ci_pending_line_is_the_same_token_and_releases_as_ci_wait() {
    let parsed =
        parse_outcome_line("LOOM_STEP_OUTCOME role=judge target=7 class=noop reason=ci-pending")
            .unwrap();
    assert_eq!(parsed.reason, "ci_pending");
    assert_eq!(release_class_of_line(&parsed), "ci_wait");
    let other = parse_outcome_line(
        "LOOM_STEP_OUTCOME role=curator target=7 class=refused reason=not-a-work-item-hold-digest",
    )
    .unwrap();
    assert_eq!(other.reason, "not_a_work_item_hold_digest");
    assert_eq!(release_class_of_line(&other), "refused");
}

/// #12729: a Champion `requeued` holds as `ci_wait` whatever gate requeued it;
/// a `skipped` stop stays on the no-progress ladder.
#[test]
fn a_champion_requeued_noop_line_releases_as_ci_wait_for_any_gate() {
    let rel = |l: &str| release_class_of_line(&parse_outcome_line(l).unwrap());
    let line = |reason: &str| {
        format!("LOOM_STEP_OUTCOME role=champion target=7 class=noop reason={reason}")
    };
    assert_eq!(rel(&line("requeued")), "ci_wait");
    assert_eq!(rel(&line("skipped")), "noop");
}

/// #14506: a step whose seat's sandbox refused every tool call ends
/// `failed` / `sandbox_unavailable` (#14455). The ledger charges the item
/// nothing for it, and the captain is told the same: the line releases as its
/// own seat-fault outcome and is never a `fast_fail`, however fast the Builder
/// step was. Before, the same step reached the captain as `fast_fail`, so a
/// broken seat parked whatever issues were drawn onto it.
#[test]
fn a_sandbox_unavailable_failure_releases_as_its_own_outcome_never_fast_fail() {
    use crate::fleet_dispatch::table::{FAST_FAIL_OUTCOME, SANDBOX_UNAVAILABLE_OUTCOME};
    use crate::step_dispatch::outcome_ledger::SANDBOX_UNAVAILABLE;
    let parsed = |class: &str, reason: &str| {
        parse_outcome_line(&format!(
            "LOOM_STEP_OUTCOME role=builder target=7 class={class} reason={reason}"
        ))
        .unwrap()
    };
    let line = parsed("failed", SANDBOX_UNAVAILABLE);
    assert_eq!(release_class_of_line(&line), SANDBOX_UNAVAILABLE_OUTCOME);
    // The captain's release as `end_step` composes it: the line's token, then
    // the fast-fail window — which no longer sees a `failed`.
    let fast = Duration::from_secs(10);
    let captain = |role: StepRole, line: &StepOutcomeLine| {
        super::capture::fast_fail_release_class(
            role,
            release_class_of_line(line),
            Some(line.reason.as_str()),
            fast,
            60,
        )
    };
    assert_eq!(captain(StepRole::Builder, &line), SANDBOX_UNAVAILABLE_OUTCOME);
    assert_eq!(captain(StepRole::Judge, &line), SANDBOX_UNAVAILABLE_OUTCOME);
    // A hyphenated spelling folds to the same token, like `ci-pending` (#13500).
    let hyphenated = parsed("failed", "sandbox-unavailable");
    assert_eq!(captain(StepRole::Builder, &hyphenated), SANDBOX_UNAVAILABLE_OUTCOME);
    // Only that class and reason: any other fast Builder failure is still the
    // item's, and the reason on another class is an ordinary token.
    for reason in ["exit_1", "crash", "unclassified", "seat_dirty"] {
        let other = parsed("failed", reason);
        assert_eq!(release_class_of_line(&other), "failed", "{reason}");
        assert_eq!(captain(StepRole::Builder, &other), FAST_FAIL_OUTCOME, "{reason}");
    }
    assert_eq!(captain(StepRole::Builder, &parsed("refused", SANDBOX_UNAVAILABLE)), "refused");
    assert_eq!(captain(StepRole::Builder, &parsed("noop", SANDBOX_UNAVAILABLE)), "noop");
}

/// #13176: a Builder that opens a PR ends on the prompt's `## Completion`
/// section. If that section does not tell it to write the outcome line, the
/// step exits 0 with no line and is recorded `no-outcome-line`.
#[test]
fn builders_completion_section_requires_a_parseable_outcome_line() {
    let prompt = include_str!("../../../../defaults/.claude/commands/loom/builder.md");
    let completion = &prompt[prompt.rfind("\n## Completion").expect("Completion section")..];
    let line = completion
        .lines()
        .filter_map(|l| l.trim().strip_prefix('`').and_then(|l| l.strip_suffix('`')))
        .find(|l| l.starts_with("LOOM_STEP_OUTCOME role=builder"))
        .expect("Completion names the builder outcome line");
    let concrete = line.replace("<n>", "13176");
    let parsed = parse_outcome_line(&concrete).expect("the template parses once <n> is filled");
    assert_eq!(parsed.class, StepOutcomeClass::Verdict);
    assert_eq!(parsed.reason, "pr_opened");
    assert_eq!(parsed.target, 13176);
}

/// #14841: a Judge step ends on the prompt's `## Completion` section, and a
/// daemon step takes its "Manual invocation" path. On Claude the session
/// wrote its outcome line as the `echo` of its last Bash call — which returns
/// to it as a tool result and is never captured — or a summary with no line
/// at all, so the step closed `class=none`. The sections that define the line
/// and that end the reply must name the template, place it in the reply's
/// own text, and refuse the tool-call shape.
#[test]
fn judges_completion_section_requires_the_outcome_line_in_the_final_reply() {
    let prompt = include_str!("../../../../defaults/.claude/commands/loom/judge.md");
    // `## Completion` lives in the on-demand `judge-evaluation.md` reference; the
    // core `judge.md` keeps Argument Handling. Both must carry the template.
    let evaluation = include_str!("../../../../defaults/.claude/commands/loom/judge-evaluation.md");
    let completion = &evaluation[evaluation
        .rfind("\n## Completion")
        .expect("Completion section")..];
    let manual = &completion[..completion
        .find("\n### Autonomous mode")
        .expect("the manual path")];
    let argument = &prompt[prompt
        .find("## Argument Handling")
        .expect("Argument Handling")..];
    let argument = &argument[..argument
        .find("\n## Label Workflow")
        .expect("Label Workflow")];
    let template = |section: &str| {
        let at = section
            .find("`LOOM_STEP_OUTCOME role=judge")
            .expect("names the judge outcome line");
        let rest = &section[at + 1..];
        rest[..rest.find('`').expect("the code span closes")].to_string()
    };
    for section in [argument, manual] {
        assert_eq!(
            template(section),
            "LOOM_STEP_OUTCOME role=judge target=<n> class=<verdict|noop|refused|failed> reason=<token>",
            "the contract's own line, in the section that ends the reply"
        );
        assert!(section.contains("#14841"), "states the failure it prevents");
        assert!(
            section
                .to_lowercase()
                .contains("never `echo` or `printf` it from a tool call"),
            "refuses the shape that never reaches the captured output"
        );
        assert!(
            section.contains("a tool call's output returns to you and is never captured"),
            "says why"
        );
        assert!(section.contains("`class=none`"), "names what the step is counted");
    }
    assert!(manual.contains("very last line"), "the line ends the reply, after the summary");
    let concrete = template(manual)
        .replace("<n>", "14841")
        .replace("<verdict|noop|refused|failed>", "verdict")
        .replace("<token>", "approved");
    let parsed = parse_outcome_line(&concrete).expect("the template parses once filled");
    assert_eq!(parsed.role, "judge");
    assert_eq!(parsed.target, 14841);
    assert_eq!(parsed.class, StepOutcomeClass::Verdict);
    assert_eq!(parsed.reason, "approved");
}

/// #14841: the retained capture of a real Claude Judge step (sanitized) that
/// posted `changes-requested` and exited 0. Its session did write the outcome
/// line — as the `echo` of its last Bash call. A tool call's stdout returns
/// to the model as that call's result; it is never on the step's captured
/// output, so the log every reader looks at holds the final reply and none
/// of the line. The parser is not at fault: the very line the session wrote
/// parses. Only its stream was wrong, and the absent line stays `none`.
#[test]
fn a_claude_judge_that_echoed_its_outcome_line_in_a_tool_call_ends_none() {
    const SWEEP: &str = "step-judge-4242-1795634287";
    const ITEM: u32 = 4242;
    let dir = tempdir().unwrap();
    let log = dir.path().join("step-judge-4242.log");
    let captured = include_str!("fixtures/claude_judge_final_message_no_line.txt");
    std::fs::write(&log, captured).unwrap();

    // The negative case: the step's own dispatch section carries no line, so
    // the capture, its projection and the release all read `none`.
    assert!(read_outcome_line(&log, SWEEP, StepRole::Judge, ITEM).is_none());
    assert_eq!(step_outcome_projection(None), ("none".to_string(), String::new()));
    assert!(section_outcome(&log, SWEEP, StepRole::Judge, ITEM).is_none());
    assert_eq!(release_class_fallback(&log, SWEEP, StepRole::Judge, ITEM), "failed");

    // The same session's transcript: the line went into its last Bash call …
    let transcript = include_str!("fixtures/claude_judge_outcome_line_echoed_in_a_tool_call.jsonl");
    let rows: Vec<serde_json::Value> = transcript
        .lines()
        .map(|l| serde_json::from_str(l).expect("a transcript row"))
        .collect();
    let block = |row: usize, kind: &str| {
        rows[row]["message"]["content"]
            .as_array()
            .expect("content blocks")
            .iter()
            .find(|b| b["type"] == kind)
            .unwrap_or_else(|| panic!("{kind} block in row {row}"))
    };
    assert_eq!(rows[0]["message"]["stop_reason"], "tool_use");
    assert_eq!(rows[2]["message"]["stop_reason"], "end_turn");
    let command = block(0, "tool_use")["input"]["command"]
        .as_str()
        .expect("the Bash command");
    let stdout = rows[1]["toolUseResult"]["stdout"]
        .as_str()
        .expect("its stdout");
    let final_text = block(2, "text")["text"].as_str().expect("the final reply");

    // … and came back to the model as that call's result …
    assert!(
        stdout.lines().any(
            |l| l == "LOOM_STEP_OUTCOME role=judge target=4242 class=verdict reason=ci-failure"
        ),
        "{stdout}"
    );
    // … but never onto the captured output: the log holds the final reply and
    // nothing of the call.
    assert!(captured.contains(final_text), "the log is that reply");
    assert!(!captured.contains("LOOM_STEP_OUTCOME"));

    // The final reply is prose alone: no prefix at all, so an absent line,
    // not a refused one.
    assert_eq!(super::capture::outcome_line_verdict(final_text, "judge", ITEM), None);

    // The line the session did write is one the parser accepts: on the
    // captured output it would have closed the step `verdict`.
    let echoed = parse_outcome_line(command).expect("the echoed line parses");
    assert_eq!(echoed.role, "judge");
    assert_eq!(echoed.target, ITEM);
    assert_eq!(echoed.class, StepOutcomeClass::Verdict);
    assert_eq!(echoed.reason, "ci_failure");
}

#[test]
fn a_step_prompt_states_its_invocation_in_its_first_and_last_line() {
    let repo = tempdir().unwrap();
    let roles = repo.path().join("defaults/roles");
    std::fs::create_dir_all(&roles).unwrap();
    for role in StepRole::ALL {
        std::fs::write(roles.join(format!("{}.md", role.role_name())), "ROLE $ARGUMENTS").unwrap();
        let invocation = role.prompt(13_521);
        let expanded = crate::worker_spawn::prompt::expand(repo.path(), &invocation).unwrap();
        let first = expanded.lines().next().unwrap();
        let last = expanded.lines().next_back().unwrap();
        assert!(first.contains(&format!("`{invocation}`")), "{role}: {first}");
        assert_eq!(first, last, "{role}");
        let arguments = invocation.split_once(' ').map_or("", |(_, rest)| rest);
        assert!(expanded.contains(&format!("\nROLE {arguments}\n")), "{role}: {arguments}");
    }
}

/// #13521: the capture-side class splits the same way, and only for it.
#[test]
fn a_no_line_builder_that_opened_a_pr_has_its_own_step_class() {
    let base = step_failure(StepRole::Builder, StepEnd::Exited(Some(0)), None, None).unwrap();
    let split = super::capture::no_outcome_line_with_pr(base);
    assert_eq!(split.class(), "step-no-outcome-line-pr-opened");
    assert_eq!(split.exit_code(), Some(0));
    let other = step_failure(StepRole::Builder, StepEnd::Exited(Some(3)), None, None).unwrap();
    assert_eq!(super::capture::no_outcome_line_with_pr(other).class(), "step-exit-nonzero");
}

/// #13521: the length cap renames `step-no-outcome-line` alone — a PR known,
/// a pushed branch and any other cause on record keep their class — and it
/// is read off the step's own dispatch section, on OpenCode only.
#[test]
fn a_no_line_builder_whose_run_was_length_capped_has_its_own_step_class() {
    use crate::observability::lifecycle::step;
    let no_line = step_failure(StepRole::Builder, StepEnd::Exited(Some(0)), None, None).unwrap();
    let capped = super::capture::no_outcome_line_length_capped(no_line.clone());
    assert_eq!(
        (capped.class(), capped.exit_code()),
        (step::NO_OUTCOME_LINE_LENGTH_CAPPED.class, Some(0))
    );
    assert_eq!(capped.class(), "step-no-outcome-line-length-capped");
    let opened = super::capture::no_outcome_line_with_pr(no_line);
    assert_eq!(
        super::capture::no_outcome_line_length_capped(opened).class(),
        "step-no-outcome-line-pr-opened"
    );
    let other = step_failure(StepRole::Builder, StepEnd::Exited(Some(3)), None, None).unwrap();
    assert_eq!(
        super::capture::no_outcome_line_length_capped(other).class(),
        "step-exit-nonzero"
    );

    let dir = tempdir().unwrap();
    let log = dir.path().join("step-builder-13521.log");
    let header = |sweep: &str| {
        format!("==== loom-daemon dispatch: t sweep_id={sweep} item=13521 step=builder ====\n")
    };
    let event = |kind: &str, reason: &str| {
        format!(
            r#"{{"type":"{kind}","timestamp":1797829400000,"sessionID":"ses_13521","part":{{"type":"step-finish","reason":"{reason}","tokens":{{"reasoning":31999,"output":1}}}}}}"#
        )
    };
    let cut = format!(
        "{}{}\n{}\n",
        header("step-builder-13521-1"),
        event("step_finish", "tool-calls"),
        event("step_finish", "length")
    );
    std::fs::write(&log, &cut).unwrap();
    assert!(super::capture::length_capped_in(&log, "step-builder-13521-1", Some("opencode")));
    // Another runtime, an unknown runtime and another dispatch's section
    // read no cap, even over the same events.
    assert!(!super::capture::length_capped_in(&log, "step-builder-13521-1", Some("claude")));
    assert!(!super::capture::length_capped_in(&log, "step-builder-13521-1", None));
    assert!(!super::capture::length_capped_in(
        &log,
        "step-builder-13521-10",
        Some("opencode")
    ));
    assert!(!super::capture::length_capped_in(
        &dir.path().join("none.log"),
        "step-builder-13521-1",
        Some("opencode")
    ));

    // A run that went on past a cut, or stopped on its own, is no cap.
    std::fs::write(&log, format!("{cut}{}\n", event("step_finish", "stop"))).unwrap();
    assert!(!super::capture::length_capped_in(
        &log,
        "step-builder-13521-1",
        Some("opencode")
    ));
    // The lease-renewal loop's own lines after the session's last event are
    // not harness events: the cap still reads.
    std::fs::write(&log, format!("{cut}lease renewed\n")).unwrap();
    assert!(super::capture::length_capped_in(&log, "step-builder-13521-1", Some("opencode")));
}

/// #13521: the retained shape of a Builder step the harness cut on the
/// model's output-length cap (sanitized; on `loom-crew-3`, 2026-12-08 to
/// 2026-12-21, 46 of the 47 OpenCode Builder steps that exited 0 with no
/// line ended this way, on `glm-5.4` with 31,866–32,000 reasoning tokens on
/// the final message). Replayed through the step's own end, it closes under
/// its own class and still records no outcome; the same events on another
/// runtime, or a final that stopped on its own, keep `step-no-outcome-line`.
#[test]
#[serial]
fn a_length_capped_builder_step_ends_under_its_own_class() {
    const ITEM: u32 = 13_521;
    for (runtime, final_reason, expected) in [
        ("opencode", "length", "step-no-outcome-line-length-capped"),
        ("opencode", "stop", "step-no-outcome-line"),
        ("claude", "length", "step-no-outcome-line"),
    ] {
        let dir = tempdir().unwrap();
        std::env::remove_var(crate::sweep_outcomes::ROLE_TICK_TELEMETRY_JOURNAL_PATH_ENV);
        let mut reg =
            crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir.path(), "", 0);
        let id = format!("step-builder-{ITEM}-1");
        let log = reg.compute_step_log_path(ITEM, StepRole::Builder);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        // The session's own stream: a tool call, then a final message the
        // cap ended with no text part (or, in the control, a `stop`).
        std::fs::write(
            &log,
            format!(
                "==== loom-daemon dispatch: t sweep_id={id} item={ITEM} step=builder ====\n\
                 {{\"type\":\"step_start\",\"sessionID\":\"ses_13521\"}}\n\
                 {{\"type\":\"tool_use\",\"sessionID\":\"ses_13521\",\"part\":{{\"type\":\"tool\",\"tool\":\"loom_read\"}}}}\n\
                 {{\"type\":\"step_finish\",\"sessionID\":\"ses_13521\",\"part\":{{\"type\":\"step-finish\",\"reason\":\"tool-calls\"}}}}\n\
                 {{\"type\":\"step_start\",\"sessionID\":\"ses_13521\"}}\n\
                 {{\"type\":\"reasoning\",\"sessionID\":\"ses_13521\",\"part\":{{\"type\":\"reasoning\",\"text\":\"…\"}}}}\n\
                 {{\"type\":\"step_finish\",\"sessionID\":\"ses_13521\",\"part\":{{\"type\":\"step-finish\",\"reason\":\"{final_reason}\",\"tokens\":{{\"reasoning\":31999,\"output\":1}}}}}}\n"
            ),
        )
        .unwrap();
        reg.entries.insert(
            id.clone(),
            SweepInfo {
                runtime: runtime.into(),
                ..SweepInfo::test_fixture(
                    id.clone(),
                    SweepKind::Step {
                        item: ITEM,
                        role: StepRole::Builder,
                    },
                    2_147_483_640,
                    log,
                )
            },
        );
        // A stand-in for `loom-daemon lease pr reap`, so the end's reap is a no-op.
        let fake_daemon = dir.path().join("fake-loom-daemon.sh");
        std::fs::write(&fake_daemon, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&fake_daemon).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_daemon, perms).unwrap();
        let _bin = crate::pr_lease_reap::daemon_bin_for_test(fake_daemon);

        let line =
            reg.end_step(&id, ITEM, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(0)), None);
        assert!(line.is_none(), "{runtime}/{final_reason}: the session wrote no line");

        let journal =
            crate::sweep_outcomes::default_role_tick_telemetry_path(&reg.config.workspace_root);
        let named = |records: &[crate::telemetry::RoleTickOutcomeRecord]| {
            records
                .iter()
                .find(|r| r.sweep_id.as_deref() == Some(id.as_str()))
                .cloned()
        };
        assert!(
            crate::sweep_registry::test_support::wait_for_condition(30_000, || {
                named(&crate::sweep_outcomes::read_all_role_tick_outcomes(&journal)).is_some()
            }),
            "{runtime}/{final_reason}: the step's record: {}",
            journal.display()
        );
        let record = named(&crate::sweep_outcomes::read_all_role_tick_outcomes(&journal)).unwrap();
        assert_eq!(record.result, crate::telemetry::RoleTickResult::Failure);
        assert_eq!(record.failure_class.as_deref(), Some(expected), "{runtime}/{final_reason}");
        assert_eq!(record.step_class.as_deref(), Some("none"));
        let _ = super::ended::take(&reg.config.workspace_root);
    }
}

/// #17036: a PR the daemon opened from the session's pushed branch is its
/// own step class, and a recovery the adopt path refused names the branch —
/// only where the end had said no more than "no PR": a cause on record that
/// says more stays. Without a pushed branch the no-PR classes are what they
/// were.
#[test]
fn a_recovered_pr_and_a_refused_recovery_have_their_own_step_classes() {
    let no_line = step_failure(StepRole::Builder, StepEnd::Exited(Some(0)), None, None).unwrap();
    assert_eq!(no_line.class(), "step-no-outcome-line");
    let noop = parse_outcome_line(
        "LOOM_STEP_OUTCOME role=builder target=1 class=noop reason=already_fixed",
    );
    let no_pr =
        step_failure(StepRole::Builder, StepEnd::Exited(Some(0)), noop.as_ref(), None).unwrap();
    assert_eq!(no_pr.class(), "step-no-pr");

    for failure in [no_line, no_pr] {
        let opened = super::capture::recovered_pr_failure(
            super::capture::no_outcome_line_with_pr(failure.clone()),
            PrRecovery::Opened(9),
        );
        assert_eq!(
            (opened.class(), opened.exit_code()),
            ("step-pr-recovered", Some(0)),
            "{failure:?}"
        );
        let refused = super::capture::recovered_pr_failure(failure, PrRecovery::Refused);
        assert_eq!((refused.class(), refused.exit_code()), ("step-no-pr-pushed-branch", Some(0)));
    }

    // A provider refusal is the more specific story for a branch left as it is.
    let exhausted = step_failure(
        StepRole::Builder,
        StepEnd::Exited(Some(0)),
        None,
        Some(ProviderRefusal::Exhausted),
    )
    .unwrap();
    assert_eq!(exhausted.class(), "step-provider-exhausted");
    assert_eq!(
        super::capture::recovered_pr_failure(exhausted.clone(), PrRecovery::Refused).class(),
        "step-provider-exhausted"
    );
    assert_eq!(
        super::capture::recovered_pr_failure(exhausted, PrRecovery::Opened(9)).class(),
        "step-pr-recovered",
        "an opened PR is the step's result whatever else is on record"
    );
    let crashed = step_failure(StepRole::Builder, StepEnd::Exited(Some(3)), None, None).unwrap();
    assert_eq!(
        super::capture::recovered_pr_failure(crashed, PrRecovery::Refused).class(),
        "step-exit-nonzero"
    );
}

/// #17036: the captain reads a daemon-opened PR as the session's own
/// verdict — progress, never a no-progress release for an item that moved —
/// and a recovery that was refused reports nothing new.
#[test]
fn a_recovered_pr_releases_as_a_verdict_to_the_captain() {
    let (class, reason) = PrRecovery::Opened(9).release_outcome().unwrap();
    assert_eq!((class, reason), ("verdict", "pr_recovered"));
    assert_eq!(class, StepOutcomeClass::Verdict.as_str());
    assert!(
        crate::fleet_dispatch::table::PROGRESS_OUTCOMES.contains(&class),
        "the captain counts it as progress"
    );
    let fast = std::time::Duration::from_secs(40);
    assert_eq!(
        super::capture::fast_fail_release_class(StepRole::Builder, class, Some(reason), fast, 60),
        "verdict",
        "a recovered PR is never a fast failure"
    );
    assert_eq!(PrRecovery::Refused.release_outcome(), None);
}

// ---- selection-time model fallback (#13873) -------------------------------

/// #13873, end-to-end on the step engine: with `roleModels.judge = fable`,
/// `modelFallback.enabled` and every pool account bad-marked
/// `[model-class:fable]`, a Judge step launches `/loom:judge` on the `opus`
/// rung — and its `loom.dispatch.step` span records
/// `model_configured=fable`, `model_launched=opus`,
/// `model_fallback_from=fable` / `_reason=no-account-for-class`.
#[test]
#[serial]
fn a_step_falls_back_a_model_rung_when_the_configured_class_is_exhausted() {
    let dir = tempdir().unwrap();
    let (reg, record) = fixture_registry(dir.path());
    let registry = Arc::new(Mutex::new(reg));
    write_config(
        dir.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "fable"}},
            "modelFallback": {"enabled": true}}}"#,
    );
    // The fixture workspace is not a git worktree, so its per-repo pool is
    // the one selection resolves: two accounts, every one fable-marked —
    // fable has nothing to select, opus still does.
    let tokens = dir.path().join(".loom").join("tokens");
    std::fs::create_dir_all(&tokens).unwrap();
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    let mut marks = String::new();
    for account in ["alpha", "beta"] {
        std::fs::write(tokens.join(format!("{account}.token")), "sk-ant-oat01-fake").unwrap();
        marks.push_str(&format!(
            "{now} {account} exhausted: hit your Fable limit [model-class:fable]\n"
        ));
    }
    std::fs::write(tokens.join(".bad_tokens"), marks).unwrap();

    let request = StepSpawnRequest::new(9_101, StepRole::Judge);
    let (outcome, signals) = capture(|| SweepRegistry::spawn_step_unlocked(&registry, &request));
    let outcome = outcome.unwrap();
    let recorded = assert_child_wrote(&record, "--model");
    let lines: Vec<&str> = recorded.lines().collect();
    let idx = lines
        .iter()
        .position(|l| *l == "arg: --model")
        .expect("--model pinned");
    assert_eq!(lines[idx + 1], "arg: opus", "launched model must be the rung: {recorded}");

    let span = signals
        .spans
        .iter()
        .find(|s| s.name.as_str() == "loom.dispatch.step")
        .unwrap();
    assert_eq!(span.attributes["loom.step.model_configured"], "fable");
    assert_eq!(span.attributes["loom.step.model_launched"], "opus");
    assert_eq!(span.attributes["loom.step.model_fallback_from"], "fable");
    assert_eq!(span.attributes["loom.step.model_fallback_reason"], "no-account-for-class");
    assert_eq!(span.attributes["loom.dispatch.admission_result"], "spawned");
    cancel_all_shared(&registry);
    let _ = outcome;
}

/// #13873 AC: with the block absent, the same exhausted-for-fable pool is
/// byte-identical to today — the step still launches on `fable` (and the
/// real wrapper's selection is what fails later), with no fallback keys on
/// the span.
#[test]
#[serial]
fn a_step_without_the_fallback_block_launches_the_configured_model() {
    let dir = tempdir().unwrap();
    let (reg, record) = fixture_registry(dir.path());
    let registry = Arc::new(Mutex::new(reg));
    write_config(
        dir.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "fable"}}}}"#,
    );
    let tokens = dir.path().join(".loom").join("tokens");
    std::fs::create_dir_all(&tokens).unwrap();
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    let mut marks = String::new();
    for account in ["alpha", "beta"] {
        std::fs::write(tokens.join(format!("{account}.token")), "sk-ant-oat01-fake").unwrap();
        marks.push_str(&format!(
            "{now} {account} exhausted: hit your Fable limit [model-class:fable]\n"
        ));
    }
    std::fs::write(tokens.join(".bad_tokens"), marks).unwrap();

    let request = StepSpawnRequest::new(9_102, StepRole::Judge);
    let (outcome, signals) = capture(|| SweepRegistry::spawn_step_unlocked(&registry, &request));
    outcome.unwrap();
    let recorded = assert_child_wrote(&record, "--model");
    let lines: Vec<&str> = recorded.lines().collect();
    let idx = lines
        .iter()
        .position(|l| *l == "arg: --model")
        .expect("--model pinned");
    assert_eq!(lines[idx + 1], "arg: fable", "no fallback may fire: {recorded}");
    let span = signals
        .spans
        .iter()
        .find(|s| s.name.as_str() == "loom.dispatch.step")
        .unwrap();
    assert_eq!(span.attributes["loom.step.model_configured"], "fable");
    assert!(!span
        .attributes
        .contains_key("loom.step.model_fallback_from"));
    cancel_all_shared(&registry);
}

/// #15413: the observed end maps onto the evidence the failed-Builder notice
/// shows: a status (a signal death is the reaper's `128 + signal`, carried as
/// the number), an unavailable status, a timeout, a cancel.
#[test]
fn a_step_end_becomes_its_termination_evidence() {
    use super::ended::Termination;
    assert_eq!(Termination::from(StepEnd::Exited(Some(1))), Termination::Status(1));
    assert_eq!(Termination::from(StepEnd::Exited(Some(137))), Termination::Status(137));
    assert_eq!(Termination::from(StepEnd::Exited(None)), Termination::StatusUnavailable);
    assert_eq!(Termination::from(StepEnd::TimedOut), Termination::TimedOut);
    assert_eq!(Termination::from(StepEnd::Cancelled), Termination::Cancelled);
}

// ---- #16802: a Builder draw escalated to Codex ------------------------------

mod glm_escalation {
    use super::*;
    use crate::observability::ops::capture::capture;
    use crate::step_dispatch::glm_escalation::{self, Escalation, Inputs};
    use crate::step_dispatch::outcome_ledger::{OutcomeClass, StepOutcome, PROVIDER_EXHAUSTED};
    use crate::sweep_registry::step_ledger::StepRun;
    use crate::sweep_registry::test_support::{lease_order_dispatch_registry, seed_token_pool};

    const ESCALATED_ITEM: u32 = 16_802;
    const OTHER_ITEM: u32 = 16_803;

    /// A non-hermetic Builder registry on a host with a healthy Claude pool
    /// and no Codex seat. Its fake `gh` logs every call.
    fn registry(ws: &Path) -> (SweepRegistry, PathBuf) {
        let (reg, gh_log, ..) = lease_order_dispatch_registry(ws, &[]);
        let commands = ws.join(".claude").join("commands").join("loom");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("builder.md"), "# builder").unwrap();
        seed_token_pool(ws, "agent-1");
        // An ordinary Builder draw walks this list onto Claude, so the launch
        // names its runtime on its span.
        write_config(ws, r#"{"runtimes":{"rolePreference":{"builder":["claude"]}}}"#);
        (reg, gh_log)
    }

    /// A Builder step that ran on the GLM route and failed, recorded the way
    /// `settle` records it: a slow failure, so the fast-fail ladder stays out.
    fn glm_failure(reg: &mut SweepRegistry, item: u32, outcome: StepOutcome) {
        struct NoForge;
        impl crate::step_dispatch::reeval_ladder::BodyForge for NoForge {
            fn body(&mut self, _: u64) -> Result<String, String> {
                Ok(String::new())
            }
            fn set_body(&mut self, _: u64, _: &str) -> Result<(), String> {
                Ok(())
            }
        }
        let run = StepRun {
            item,
            step: StepRole::Builder,
            sweep_id: format!("step-builder-{item}-1"),
            outcome,
            ran_for: Duration::from_secs(900),
            failure_class: None,
            attempt: Some(super::ended::AttemptEvidence {
                runtime: Some(glm_escalation::GLM_ROUTE.to_string()),
                ..Default::default()
            }),
            inputs: Some(Inputs {
                body: Some("body-a".to_string()),
                pr_head: None,
            }),
        };
        reg.record_step_outcome(&run, &mut NoForge);
    }

    fn spawn(
        registry: &Arc<std::sync::Mutex<SweepRegistry>>,
        item: u32,
    ) -> (Result<DispatchOutcome>, Vec<crate::telemetry::trace::SpanRecord>) {
        let (result, signals) = capture(|| {
            SweepRegistry::spawn_step_unlocked(
                registry,
                &StepSpawnRequest::new(item, StepRole::Builder),
            )
        });
        (result, signals.spans)
    }

    /// Whether the forge log shows the two reads of `item`'s inputs.
    fn inputs_read(calls: &str, item: u32) -> bool {
        calls.contains(&format!("api repos/rjwalters/loom/issues/{item}"))
            && calls.contains(&format!(
                "api repos/rjwalters/loom/pulls?state=open&head=rjwalters:feature/issue-{item}&per_page=1"
            ))
    }

    /// An ordinary Builder draw on this host: launched, on Claude, not escalated.
    fn assert_ordinary_draw(spans: &[crate::telemetry::trace::SpanRecord]) {
        let span = step_span(spans);
        assert_eq!(span.attributes["loom.dispatch.admission_result"], "spawned");
        assert_eq!(span.attributes["loom.runtime"], "claude");
        assert!(!span.attributes.contains_key("loom.role_draw.escalated"));
    }

    fn step_span(
        spans: &[crate::telemetry::trace::SpanRecord],
    ) -> &crate::telemetry::trace::SpanRecord {
        spans
            .iter()
            .find(|s| s.name.as_str() == "loom.dispatch.step")
            .expect("the attempt's span")
    }

    /// Two failed GLM Builder attempts on an issue, then no Codex headroom:
    /// the issue's next Builder draw is refused before any claim and waits,
    /// while Claude is healthy and listed for the role. Its span says the
    /// draw was escalated, from OpenCode, on two failures. A second issue
    /// follows its ordinary draw onto Claude, and the forge is asked for the
    /// inputs of the escalated issue alone.
    #[test]
    #[serial]
    fn an_issue_with_two_glm_failures_waits_for_codex_and_never_takes_claude() {
        let dir = tempdir().unwrap();
        let (mut reg, gh_log) = registry(dir.path());
        glm_failure(
            &mut reg,
            ESCALATED_ITEM,
            StepOutcome::new(OutcomeClass::Refused, PROVIDER_EXHAUSTED),
        );
        glm_failure(
            &mut reg,
            ESCALATED_ITEM,
            StepOutcome::new(OutcomeClass::Failed, "unclassified"),
        );
        assert!(reg.builder_escalation_pending(ESCALATED_ITEM));
        assert!(!reg.builder_escalation_pending(OTHER_ITEM));
        let registry = Arc::new(std::sync::Mutex::new(reg));

        let (result, spans) = spawn(&registry, ESCALATED_ITEM);
        let refusal = result.unwrap_err().downcast::<StepRefusal>().unwrap();
        assert_eq!(refusal.reason, glm_escalation::WAIT_REASON, "{refusal}");
        assert_eq!(
            refusal.escalation.as_deref(),
            Some(&Escalation {
                from: "opencode".to_string(),
                failures: 2,
            })
        );
        let span = step_span(&spans);
        assert_eq!(span.attributes["loom.dispatch.admission_result"], "refused");
        assert_eq!(span.attributes["loom.dispatch.reason"], glm_escalation::WAIT_REASON);
        assert!(!span.attributes.contains_key("loom.runtime"), "no runtime served it");
        assert_eq!(span.attributes["loom.role_draw.escalated"], "true");
        assert_eq!(span.attributes["loom.role_draw.escalated_from"], "opencode");
        assert_eq!(span.attributes["loom.role_draw.escalated_failures"], "2");
        // The refusal came before any claim: no lock, no spawn.
        let reg = registry.lock().unwrap();
        assert!(!reg
            .config
            .locks_dir()
            .join(format!("issue-{ESCALATED_ITEM}"))
            .exists());
        assert!(!dir.path().join("spawn-invocations.log").exists(), "never Claude");
        // The streak stands: the next draw is still escalated.
        assert!(reg.builder_escalation_pending(ESCALATED_ITEM));
        drop(reg);

        // The forge was asked for the escalated issue's inputs, once.
        let calls = std::fs::read_to_string(&gh_log).unwrap_or_default();
        let issue_reads = calls
            .lines()
            .filter(|line| {
                line.contains(&format!("api repos/rjwalters/loom/issues/{ESCALATED_ITEM}"))
            })
            .count();
        assert_eq!(issue_reads, 1, "{calls}");
        assert!(inputs_read(&calls, ESCALATED_ITEM), "{calls}");

        // A second issue follows its ordinary draw: it launches, on Claude.
        let (result, spans) = spawn(&registry, OTHER_ITEM);
        result.unwrap();
        assert_ordinary_draw(&spans);
        assert_child_wrote(&dir.path().join("spawn-invocations.log"), "spawned");
        let calls = std::fs::read_to_string(&gh_log).unwrap_or_default();
        assert!(!inputs_read(&calls, OTHER_ITEM), "no streak: no inputs read\n{calls}");

        let mut reg = registry.lock().unwrap();
        cancel_all(&mut reg);
    }

    /// One GLM failure is not enough: the issue's next Builder draw follows
    /// its ordinary route.
    #[test]
    #[serial]
    fn one_glm_failure_leaves_the_draw_ordinary() {
        let dir = tempdir().unwrap();
        let (mut reg, gh_log) = registry(dir.path());
        glm_failure(
            &mut reg,
            OTHER_ITEM,
            StepOutcome::new(OutcomeClass::Refused, PROVIDER_EXHAUSTED),
        );
        let registry = Arc::new(std::sync::Mutex::new(reg));
        let (result, spans) = spawn(&registry, OTHER_ITEM);
        result.unwrap();
        assert_ordinary_draw(&spans);
        let mut reg = registry.lock().unwrap();
        cancel_all(&mut reg);
        let calls = std::fs::read_to_string(&gh_log).unwrap_or_default();
        assert!(!inputs_read(&calls, OTHER_ITEM), "{calls}");
    }

    /// A changed issue body unpins the draw at the decision: the forge says
    /// the body moved since the failures, the streak is reset, and the draw
    /// follows its ordinary route onto Claude.
    #[test]
    #[serial]
    fn a_moved_issue_body_unpins_the_draw() {
        let dir = tempdir().unwrap();
        let (mut reg, gh_log) = registry(dir.path());
        // The streak was recorded against the digest of another body: the
        // fixture's `gh` answers the issue read with a blank line, which is
        // the body the failures saw.
        glm_failure(
            &mut reg,
            ESCALATED_ITEM,
            StepOutcome::new(OutcomeClass::Refused, PROVIDER_EXHAUSTED),
        );
        glm_failure(
            &mut reg,
            ESCALATED_ITEM,
            StepOutcome::new(OutcomeClass::Refused, PROVIDER_EXHAUSTED),
        );
        let registry = Arc::new(std::sync::Mutex::new(reg));
        // Now the body reads differently.
        let fake_gh = registry.lock().unwrap().config.gh_bin.clone().unwrap();
        let original = std::fs::read_to_string(&fake_gh).unwrap();
        let with_body = original.replace(
            "if [[ \"$1\" == \"api\" && \"$2\" == repos/* ]]; then",
            "if [[ \"$1\" == \"api\" && \"$2\" == repos/* && \"$2\" != *pulls* ]]; then printf '{\"body\":\"edited\"}\\n'; exit 0; fi\n             if [[ \"$1\" == \"api\" && \"$2\" == repos/* ]]; then",
        );
        std::fs::write(&fake_gh, with_body).unwrap();
        let (result, spans) = spawn(&registry, ESCALATED_ITEM);
        result.unwrap();
        assert_ordinary_draw(&spans);
        let mut reg = registry.lock().unwrap();
        assert!(!reg.builder_escalation_pending(ESCALATED_ITEM), "the streak was reset");
        cancel_all(&mut reg);
        let calls = std::fs::read_to_string(&gh_log).unwrap_or_default();
        assert!(inputs_read(&calls, ESCALATED_ITEM), "{calls}");
    }

    /// The escalation a launch was pinned by rides to its `loom.sweep` close:
    /// stored at the spawn, spent at the end.
    #[test]
    #[serial]
    fn a_steps_escalation_rides_to_its_close_and_is_spent_there() {
        let dir = tempdir().unwrap();
        let (mut reg, _) = fixture_registry(dir.path());
        let escalation = Escalation {
            from: "opencode".to_string(),
            failures: 2,
        };
        let request = StepSpawnRequest::new(9_168, StepRole::Builder);
        let launch = StepLaunch {
            command: Default::default(),
            admission: crate::runtime_preference::DispatchAdmission::none(),
            model: None,
            effort: None,
            model_configured: None,
            model_fallback: None,
            profile_model: None,
            selection: None,
            escalation: Some(escalation.clone()),
        };
        let sweep_id = "step-builder-9168-1".to_string();
        let prepared = reg
            .spawn_prepared_step(&request, &sweep_id, launch, false, None)
            .unwrap();
        assert!(reg.step_escalations.is_empty(), "nothing stored before the spawn is recorded");
        let outcome = reg
            .finish_step_spawn(prepared, "agent-1".to_string(), "codex".to_string(), None)
            .unwrap();
        assert_eq!(outcome.sweep_id, sweep_id);
        assert_eq!(reg.step_escalations.get(&sweep_id), Some(&escalation));
        // An ordinary step stores nothing.
        reg.end_step(
            &sweep_id,
            9_168,
            StepRole::Builder,
            Utc::now(),
            StepEnd::Exited(Some(0)),
            None,
        );
        assert!(!reg.step_escalations.contains_key(&sweep_id), "spent at the close");
    }
}

#[test]
fn doctor_grant_reservations_only_cancel_on_confirmed_preflight_refusal() {
    let nonce = uuid::Uuid::new_v4();
    let refused = "spawn-claude: token selection failed";
    assert_eq!(grant_preflight(refused, false, false, nonce), None);
    assert_eq!(
        grant_preflight(refused, true, false, nonce),
        Some(Err("token_selection_failed"))
    );
    assert_eq!(
        grant_preflight("# MCP_PREFLIGHT_FAILED", true, false, nonce),
        Some(Err("spawn_failed"))
    );
    assert_eq!(grant_preflight("wrapper was interrupted", true, false, nonce), None);
    assert_eq!(grant_preflight("account selected", false, false, nonce), None);
    assert_eq!(
        grant_preflight("worker startup error", true, true, nonce),
        Some(Err("spawn_failed"))
    );
    let started = format!("{refused}\n# LOOM_CLI_START runtime=claude\n");
    assert_eq!(grant_preflight(&started, true, false, nonce), Some(Ok(())));
}

#[test]
fn managed_codex_settles_a_doctor_grant_at_the_worker_boundary() {
    let nonce = uuid::Uuid::new_v4();
    use crate::session_exec::{
        CODEX_STARTED_MARKER, CODEX_TRANSPORT_ADMITTED, CODEX_TRANSPORT_REFUSED,
    };
    let legacy = "# LOOM_CLI_START runtime=codex";
    let adapter = "# LOOM_CLI_START runtime=codex transport=session-exec";
    let stale = "# LOOM_SESSION_REFUSAL v=1 category=SESSION_MOUNT_STALE";
    let refused = format!("{adapter}\n{stale}\n{CODEX_TRANSPORT_REFUSED}\n");
    let admitted = format!("{adapter}\n{CODEX_TRANSPORT_ADMITTED}\n");
    let started = format!("{admitted}{CODEX_STARTED_MARKER}\n");
    assert_eq!(grant_preflight(adapter, false, false, nonce), None);
    assert_eq!(grant_preflight(adapter, true, false, nonce), None);
    assert_eq!(grant_preflight(legacy, true, false, nonce), None);
    assert_eq!(grant_preflight(&refused, false, false, nonce), None);
    assert_eq!(grant_preflight(&refused, true, false, nonce), Some(Err("spawn_failed")));
    assert_eq!(grant_preflight(&admitted, true, false, nonce), None);
    assert_eq!(grant_preflight(&started, false, false, nonce), Some(Ok(())));
    // Output after the host delivered the lease cannot claim preflight refusal.
    let forged_refusal = format!("{admitted}{stale}\n{CODEX_TRANSPORT_REFUSED}\n");
    assert_eq!(grant_preflight(&forged_refusal, true, false, nonce), None);
    let proof = crate::session_exec::worker_refusal_report(nonce);
    let refused_by_worker = format!("{admitted}{proof}\n");
    assert_eq!(
        grant_preflight(&refused_by_worker, true, false, nonce),
        Some(Err("spawn_failed"))
    );
    assert_eq!(grant_preflight(&refused_by_worker, true, false, uuid::Uuid::new_v4()), None);
    assert_eq!(grant_preflight(&refused_by_worker, false, false, nonce), None);
    assert_eq!(grant_preflight(&format!("{started}{proof}"), true, false, nonce), Some(Ok(())));
    let legacy_session = format!("{legacy}\nsession id: 019b0000-0000-7000-8000-000000000002");
    assert_eq!(grant_preflight(&legacy_session, false, false, nonce), Some(Ok(())));
    assert_eq!(
        grant_preflight("# LOOM_CLI_START runtime=codex transport=direct", false, false, nonce),
        Some(Ok(()))
    );
}

/// #16601: a Builder that edited its managed worktree and then died on the
/// captured 1302 leaves the worktree and its uncommitted sentinel exactly as
/// they are, and the pair's ledger entry takes the relaunch: pinned to the
/// runtime the launch ran on, after the refused key's own cooldown, charged
/// nothing (no fast-fail ladder, no repeat-cap run). Abandoned — no runtime
/// that can see the worktree could take it — the retry ends, the window
/// stands, and the worktree stays.
#[test]
#[serial]
fn a_rate_limited_builder_keeps_its_worktree_and_arms_its_relaunch() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    use crate::api_keys_pool::{ingest::LAUNCH_RECORD_PREFIX, paths, registry as keys};
    use crate::step_dispatch::outcome_ledger::{self, CooldownCause, Effect};
    use crate::step_dispatch::rate_limit_retry::RelaunchPlan;
    const ITEM: u32 = 16_601;
    let id = "step-builder-16601-1";
    let dir = tempdir().unwrap();
    let mut reg =
        crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir.path(), "", 0);
    let pool = paths::per_repo_api_keys_dir(&reg.config.workspace_root);
    keys::add(&pool, "loomtest", "rate-seat", "LOOM_TEST_KEY_16601", "fake-key", false).unwrap();
    let launch = serde_json::json!({
        "schema": 1, "runtime": "opencode", "model": "glm-5.3-flash",
        "credentialSource": "pool", "credentialProvider": "loomtest",
        "credentialAccount": "rate-seat",
    });
    let step = [
        r#"{"type":"text","text":"Editing capture.rs"}"#,
        r#"{"type":"tool_use","tool":"loom_edit","input":{"path":"capture.rs"}}"#,
        r#"{"type":"tool_result","tool":"loom_edit","output":"ok"}"#,
        r#"{"type":"step_finish","tool":"loom_edit"}"#,
    ]
    .join("\n");
    let log = reg.compute_step_log_path(ITEM, StepRole::Builder);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(
        &log,
        format!(
            "==== loom-daemon dispatch: t sweep_id={id} item={ITEM} step=builder ====\n\
             {LAUNCH_RECORD_PREFIX}{launch}\n# LOOM_CLI_START runtime=opencode\n\
             {step}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n"
        ),
    )
    .unwrap();
    reg.entries.insert(
        id.to_string(),
        SweepInfo {
            token_name: UNKNOWN_TOKEN_NAME.to_string(),
            runtime: "opencode".into(),
            ..SweepInfo::test_fixture(
                id.to_string(),
                SweepKind::Step {
                    item: ITEM,
                    role: StepRole::Builder,
                },
                2_147_483_640,
                log,
            )
        },
    );
    // The managed worktree the refused session edited: an uncommitted
    // sentinel, nothing committed, no PR.
    let worktree = crate::worktree_root::worktree_root_readable(&reg.config.workspace_root)
        .join(format!("issue-{ITEM}"));
    std::fs::create_dir_all(worktree.join("src")).unwrap();
    let sentinel = worktree.join("src").join("sentinel");
    std::fs::write(&sentinel, "edited before the 1302").unwrap();
    let read_sentinel = || std::fs::read_to_string(&sentinel).unwrap();

    // The reaper's death pass: the exit-time provider feedback, then the end.
    reg.apply_provider_health_feedback(&id.to_string(), Some(1));
    let line =
        reg.end_step(id, ITEM, StepRole::Builder, Utc::now(), StepEnd::Exited(Some(1)), None);
    assert!(line.is_none(), "the provider ended the session before it wrote a line");
    assert_eq!(read_sentinel(), "edited before the 1302", "the end leaves the worktree alone");

    // The ledger's input: the refusal with the mark's key and deadline, on
    // the runtime the launch ran.
    let queued = super::ended::take(&reg.config.workspace_root);
    let [ended] = queued
        .try_into()
        .expect("one ended step queued for the ledger");
    assert_eq!(ended.provider_refusal, Some(ProviderRefusal::RateLimited));
    let cooldown = ended
        .attempt
        .rate_limit
        .clone()
        .expect("the rate limit's mark rides to the ledger (#16601)");
    assert!(
        cooldown
            .resets_at
            .is_some_and(|at| at > u64::try_from(Utc::now().timestamp()).unwrap()),
        "the mark named the key's deadline: {cooldown:?}"
    );
    assert_eq!(ended.attempt.runtime.as_deref(), Some("opencode"));
    let run = crate::step_dispatch::step_end::run_of(&ended, None, None);
    assert_eq!(run.outcome.reason, outcome_ledger::RATE_LIMITED);

    struct NoForge;
    impl crate::step_dispatch::reeval_ladder::BodyForge for NoForge {
        fn body(&mut self, _: u64) -> Result<String, String> {
            Ok(String::new())
        }
        fn set_body(&mut self, _: u64, _: &str) -> Result<(), String> {
            Ok(())
        }
    }
    let rec = reg.record_step_outcome(&run, &mut NoForge);
    assert_eq!(rec.effect, Effect::Uncharged, "no item-failure attempt is charged");
    assert!(!rec.repeat_capped);
    let now = Utc::now();
    assert_eq!(
        reg.step_relaunch(ITEM, StepRole::Builder),
        Some(RelaunchPlan::Pinned {
            runtime: "opencode".into()
        }),
        "the next draw of the pair on this host is the relaunch, on the runtime it ran on"
    );
    let cooldowns = reg.step_cooldowns(now);
    assert!(
        cooldowns.is_cooling(ITEM, StepRole::Builder, now),
        "not before the key's deadline"
    );
    assert_eq!(cooldowns.cause(ITEM, StepRole::Builder), Some(CooldownCause::RateLimitRetry));
    assert_eq!(
        cooldowns.until(ITEM, StepRole::Builder),
        chrono::DateTime::from_timestamp(i64::try_from(cooldown.resets_at.unwrap()).unwrap(), 0),
        "the window is the refused key's own deadline"
    );

    // Abandoned: the retry ends, the window stands, and the worktree is left
    // exactly as the refused session left it.
    reg.abandon_rate_limit_retry(ITEM, StepRole::Builder);
    assert_eq!(reg.step_relaunch(ITEM, StepRole::Builder), None);
    assert!(
        reg.step_cooldowns(now)
            .is_cooling(ITEM, StepRole::Builder, now),
        "no immediate retry: the window stands"
    );
    assert_eq!(read_sentinel(), "edited before the 1302");
    assert!(worktree.is_dir());
}

/// #16601: a relaunch prepares no private clone — `contain` refuses with the
/// relaunch's obligation, since a private-clone session cannot see the
/// worktree the refused launch left its edits in — and the refusal stays the
/// ordinary `runtime_rejected`, whose line the spawn reads the note off to
/// abandon the retry.
#[test]
fn a_relaunch_refuses_containment_and_keeps_its_ordinary_refusal_token() {
    use crate::runtime_admission::{RuntimeRejection, RuntimeSource, CONTAINMENT_SATISFIES};
    use crate::runtime_preference::ContainmentPreparer;
    use crate::step_dispatch::rate_limit_retry::CONTAINMENT_NOTE;
    use crate::tokens_pool::private_workspace::{containment::Preparer, JobKind};

    let rejection = RuntimeRejection {
        role: "builder".into(),
        runtime: "codex".into(),
        source: RuntimeSource::Preference,
        unmet_capabilities: vec![CONTAINMENT_SATISFIES.into()],
        reason: "unmet capabilities: worktreeIsolation".into(),
        exhausted_summary_line: None,
    };
    assert!(rejection.containment_eligible());
    let mut preparer = Preparer::new(
        Path::new("/ws"),
        JobKind::Sweep,
        Some(16_601),
        "step-builder-x".into(),
        Box::new(|_, _| None),
    );
    preparer.bar_containment(CONTAINMENT_NOTE);
    let refused = preparer
        .contain("builder", None, None, rejection.clone())
        .unwrap_err();
    assert!(refused.refusal_line().contains(CONTAINMENT_NOTE), "{refused}");
    assert_eq!(launch_refusal(&refused, None, false).reason, "runtime_rejected");
    assert!(preparer.take().is_none(), "no private clone was prepared");
}

/// #16601: a fallback relaunch's given-up runtimes join the request's own
/// exclusions once, and a pinned relaunch or an ordinary launch adds none
/// without copying the request's list.
#[test]
fn a_fallback_relaunchs_given_up_runtimes_join_the_launch_exclusions() {
    use crate::step_dispatch::rate_limit_retry::RelaunchPlan;
    let mut request = StepSpawnRequest::new(16_601, StepRole::Judge);
    assert!(matches!(launch_exclusions(&request, None), std::borrow::Cow::Borrowed(_)));
    request.exclude_runtimes = vec!["claude".into()];
    let fallback = RelaunchPlan::Fallback {
        excluded: vec!["claude".to_string(), "codex".to_string()],
    };
    assert_eq!(
        launch_exclusions(&request, Some(&fallback))
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["claude", "codex"],
        "each runtime once"
    );
    let pinned = RelaunchPlan::Pinned {
        runtime: "codex".into(),
    };
    assert!(matches!(
        launch_exclusions(&request, Some(&pinned)),
        std::borrow::Cow::Borrowed(_)
    ));
}

#[test]
#[serial]
#[serial_test::serial(loom_config_env)]
fn saved_codex_step_cannot_override_a_new_sandbox_policy() {
    use crate::env_test_support::EnvGuard;
    use crate::step_dispatch::session_ledger::{self, Ledger, SessionRecord};
    let _env = EnvGuard::set(session_ledger::ENABLED_ENV, "1")
        .and_set("LOOM_SHARED_ACCOUNTS_ROOT", Some("".as_ref()))
        .and_set("LOOM_CODEX_SANDBOX", None)
        .and_set("LOOM_CODEX_SESSION_EXEC", None)
        .and_set("LOOM_CODEX_CONTAINER_SANDBOX", None);
    let ws = tempdir().unwrap();
    let profiles = tempdir().unwrap();
    let _profiles = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let home = profiles.path().join("test");
    let sessions = home.join("sessions");
    let id = uuid::Uuid::new_v4().to_string();
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(home.join("auth.json"), "{}").unwrap();
    std::fs::write(sessions.join(format!("rollout-test-{id}.jsonl")), "{}").unwrap();
    let request = StepSpawnRequest::new(9250, StepRole::Judge);
    let mut record = SessionRecord {
        item: request.item,
        role: request.role,
        host: crate::host_identity::lease_host_identity(),
        runtime: "codex".into(),
        session_id: id,
        account: Some("test".into()),
        session_store: Some(home.display().to_string()),
        container: None,
        sandbox: Some("workspace-write".into()),
        ended_at: Utc::now(),
        context_size: 2,
    };
    let save = |r: &SessionRecord| {
        session_ledger::save(
            ws.path(),
            &Ledger {
                records: vec![r.clone()],
            },
        )
        .unwrap();
    };
    let resume = || SweepRegistry::step_session_resume_for(ws.path(), &request, Some("codex"));
    save(&record);
    assert!(resume().is_some(), "the daemon requests workspace-write by default");
    {
        let _restart = EnvGuard::set("LOOM_CODEX_SANDBOX", "read-only");
        assert!(resume().is_none(), "a saved mode cannot undo read-only");
        record.sandbox = None;
        save(&record);
        assert!(resume().is_none(), "a missing mode cannot clear read-only");
        record.sandbox = Some("read-only".into());
        save(&record);
        assert!(resume().is_some());
    }
    record.sandbox = Some("danger-full-access".into());
    save(&record);
    assert!(resume().is_none(), "an expired host override cannot survive a restart");
    record.container = Some("loom-codex-session-test".into());
    std::fs::write(home.join(".session-managed.json"), "{}").unwrap();
    save(&record);
    assert_eq!(resume().unwrap().requested_sandbox(), None, "only posture can grant access");
    let _sandbox = EnvGuard::set("LOOM_CODEX_CONTAINER_SANDBOX", "codex");
    assert!(resume().is_none(), "the container now keeps the Codex sandbox");
}

#[test]
#[serial]
#[serial_test::serial(loom_config_env)]
fn codex_step_session_resume_threads_container_and_sandbox_and_rejects_runtime_mismatch() {
    use crate::env_test_support::EnvGuard;
    use crate::step_dispatch::session_ledger::{self, Ledger, SessionRecord};
    use crate::tokens_pool::profile_root_env::ProfileRootEnv;

    const CODEX_SID: &str = "019b0000-0000-7000-8000-000000000077";

    let dir = tempdir().unwrap();
    let profiles_tmp = tempdir().unwrap();
    let defaults_file = profiles_tmp.path().join("defaults.json");
    std::fs::write(&defaults_file, "{}").unwrap();
    let profiles = profiles_tmp.path().join("codex-profiles");
    let seat_dir = profiles.join("seat01");
    let rollout_dir = seat_dir.join("sessions/2026/12/31");
    std::fs::create_dir_all(&rollout_dir).unwrap();
    std::fs::write(seat_dir.join("auth.json"), "{}").unwrap();
    std::fs::write(
        rollout_dir.join(format!("rollout-2026-12-31T10-00-00-{CODEX_SID}.jsonl")),
        b"{\"type\":\"session_meta\"}\n",
    )
    .unwrap();

    let (mut reg, _) = fixture_registry(dir.path());
    std::fs::create_dir_all(dir.path().join(".loom-local")).unwrap();
    std::fs::write(
        dir.path().join(".loom-local/fleet-repo.json"),
        r#"{"autonomous":{"stepSessionResume":{"enabled":true}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".loom/accounts.json"),
        r#"{"version":1,"accounts":[{"provider":"codex","name":"seat01","credential_kind":"codex_home","credential_reference":"seat01","enabled":true}]}"#,
    )
    .unwrap();

    let _home = crate::tokens_pool::codex_home_env::lock();
    let _profile_root = ProfileRootEnv::set(&profiles);
    let _env = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults_file)
        .and_set("LOOM_PROMPT_PROFILE", Some("minimal".as_ref()))
        .and_set("LOOM_CODEX_SANDBOX", None)
        .and_set("LOOM_CODEX_SESSION_EXEC", Some("1".as_ref()))
        .and_set("LOOM_CODEX_CONTAINER_SANDBOX", Some("codex".as_ref()))
        .and_set(session_ledger::ENABLED_ENV, None);

    session_ledger::save(
        dir.path(),
        &Ledger {
            records: vec![SessionRecord {
                item: 9_250,
                role: StepRole::Builder,
                host: crate::host_identity::lease_host_identity(),
                runtime: "codex".into(),
                session_id: CODEX_SID.into(),
                account: Some("seat01".into()),
                session_store: Some(seat_dir.display().to_string()),
                container: Some("loom-codex-session-seat01".into()),
                sandbox: Some("workspace-write".into()),
                ended_at: Utc::now(),
                context_size: 24,
            }],
        },
    )
    .unwrap();

    let request = StepSpawnRequest::new(9_250, StepRole::Doctor);
    // A Builder session has never seen the Doctor contract. A resume with
    // just a reminder (or a bare slash invocation) must run fresh instead.
    assert!(SweepRegistry::step_session_resume_for(dir.path(), &request, Some("codex")).is_none());
    let roles = dir.path().join(".loom/roles/minimal");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("doctor.md"), " \n").unwrap();
    assert!(SweepRegistry::step_session_resume_for(dir.path(), &request, Some("codex")).is_none());
    std::fs::write(
        roles.join("doctor.md"),
        include_str!("../../../../defaults/roles/minimal/doctor.md"),
    )
    .unwrap();
    // Mismatched admitted runtime never attempts a cross-runtime resume.
    assert!(SweepRegistry::step_session_resume_for(dir.path(), &request, Some("claude")).is_none());
    let resume =
        SweepRegistry::step_session_resume_for(dir.path(), &request, Some("codex")).unwrap();
    assert_eq!(resume.runtime, "codex");
    assert_eq!(resume.session_id, CODEX_SID);
    assert_eq!(resume.account.as_deref(), Some("seat01"));
    assert_eq!(resume.session_store.as_deref(), Some(seat_dir.to_str().unwrap()));
    assert_eq!(resume.container.as_deref(), Some("loom-codex-session-seat01"));
    assert_eq!(resume.sandbox.as_deref(), Some("workspace-write"));

    // Verify DispatchSession::resumed applies all Codex resume env vars to the child command.
    let mut cmd = Command::new("true");
    crate::sweep_registry::resume_handle::DispatchSession::resumed(
        "step-doctor-9250-1",
        dir.path(),
        &resume,
    )
    .unwrap()
    .apply_env(&mut cmd);
    let env_val = |key: &str| {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    };
    assert_eq!(env_val("LOOM_RESUME_SESSION_ID").as_deref(), Some(CODEX_SID));
    assert_eq!(env_val("LOOM_CODEX_HOME").as_deref(), Some(seat_dir.to_str().unwrap()));
    assert_eq!(env_val("LOOM_ACCOUNT_NAME").as_deref(), Some("seat01"));
    assert_eq!(env_val("LOOM_CODEX_SESSION_EXEC").as_deref(), Some("1"));
    assert!(
        !cmd.get_envs().any(|(key, _)| key == "LOOM_CODEX_SANDBOX"),
        "a new step must inherit the current sandbox unchanged"
    );
    let prompt = crate::roll_pause::resume::codex_resume_prompt(
        CODEX_SID,
        env_val("LOOM_RESUME_PROMPT").as_deref(),
        env_val("LOOM_CODEX_HOME").as_deref(),
    )
    .unwrap();
    for required in [
        "/loom:doctor 9250",
        "Target: `9250`",
        "Pre-claim gate",
        "doctor-handback",
        "LOOM_STEP_OUTCOME role=doctor",
    ] {
        assert!(prompt.contains(required), "missing {required} in the final prompt");
    }
    assert!(!prompt.contains("$ARGUMENTS"));

    // Spawning the resumed Codex step does not mis-record it in the Claude `noted` map.
    let launch = SweepRegistry::resolve_step_launch(&reg.config, &request, None).unwrap();
    assert_eq!(
        launch
            .command
            .resume
            .as_ref()
            .and_then(|r| r.container.as_deref()),
        Some("loom-codex-session-seat01")
    );
    let sweep_id = generate_sweep_id(&request.kind());
    reg.acquire_pr_lock(request.item, &sweep_id).unwrap();
    let mut prepared = reg
        .spawn_prepared_step(&request, &sweep_id, launch, false, None)
        .unwrap();
    assert!(
        session_ledger::peek_session(dir.path(), &sweep_id).is_none(),
        "a Codex resume must not be noted as a Claude session"
    );
    let (token_name, runtime, death) = prepared.poll();
    reg.finish_step_spawn(prepared, token_name, runtime, death)
        .unwrap();
    cancel_all(&mut reg);
}
