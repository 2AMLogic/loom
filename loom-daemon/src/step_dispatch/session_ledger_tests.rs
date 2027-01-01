#![allow(clippy::unwrap_used)]

use super::*;
use chrono::TimeZone;

const SID: &str = "0d3b6f0e-1111-4222-8333-444455556666";
const HOST: &str = "host-a";

fn at(mins: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 16, 12, 0, 0).unwrap() + chrono::Duration::minutes(mins)
}

fn record(item: u32, role: StepRole, host: &str, ended: i64, size: u64) -> SessionRecord {
    SessionRecord {
        item,
        role,
        host: host.into(),
        runtime: "claude".into(),
        session_id: SID.into(),
        account: None,
        session_store: None,
        container: None,
        sandbox: None,
        ended_at: at(ended),
        context_size: size,
    }
}

fn on() -> Config {
    Config {
        enabled: true,
        ..Config::default()
    }
}

fn ledger(records: Vec<SessionRecord>) -> Ledger {
    Ledger { records }
}

fn run(l: &Ledger, role: StepRole, now: i64, cfg: &Config, reachable: bool) -> Decision {
    decide(l, 7, role, at(now), HOST, cfg, &|r| reachable.then_some(r.context_size))
}

fn reason(d: &Decision) -> Option<FreshReason> {
    match d {
        Decision::Fresh { reason, .. } => Some(*reason),
        Decision::Resume(_) => None,
    }
}

#[test]
fn off_by_default() {
    assert!(!Config::default().enabled);
    let l = ledger(vec![record(7, StepRole::Judge, HOST, 0, 10)]);
    assert_eq!(
        reason(&run(&l, StepRole::Judge, 5, &Config::default(), true)),
        Some(FreshReason::Disabled)
    );
}

#[test]
fn config_precedence_is_env_over_block_over_default() {
    let block = serde_json::json!({"enabled": true, "ttlSecs": 60, "contextCapBytes": 9});
    let c = Config::from_parts(Some(&block), None);
    assert!(c.enabled);
    assert_eq!((c.ttl, c.context_cap), (Duration::from_secs(60), 9));
    assert!(!Config::from_parts(Some(&block), Some("0")).enabled);
    assert!(Config::from_parts(None, Some("true")).enabled);
    assert!(!Config::from_parts(None, None).enabled);
}

#[test]
fn judge_re_review_resumes_the_prior_judge() {
    let l = ledger(vec![record(7, StepRole::Judge, HOST, 0, 10)]);
    let d = run(&l, StepRole::Judge, 30, &on(), true);
    assert!(matches!(d, Decision::Resume(r) if r.role == StepRole::Judge));
}

#[test]
fn builder_retry_resumes_its_own() {
    let l = ledger(vec![record(7, StepRole::Builder, HOST, 0, 10)]);
    assert!(matches!(run(&l, StepRole::Builder, 5, &on(), true), Decision::Resume(_)));
}

#[test]
fn a_judge_never_resumes_an_author() {
    assert_eq!(
        may_resume(StepRole::Builder, StepRole::Judge),
        Err(Refusal::JudgeMayNotResumeAuthor)
    );
    assert_eq!(
        may_resume(StepRole::Doctor, StepRole::Judge),
        Err(Refusal::JudgeMayNotResumeAuthor)
    );
    // Even with only author sessions on the item, the Judge runs fresh.
    let l = ledger(vec![
        record(7, StepRole::Builder, HOST, 0, 10),
        record(7, StepRole::Doctor, HOST, 1, 10),
    ]);
    assert_eq!(reason(&run(&l, StepRole::Judge, 5, &on(), true)), Some(FreshReason::NoRecord));
}

#[test]
fn doctor_prefers_its_own_last_session_then_the_builders() {
    let mut doctor = record(7, StepRole::Doctor, HOST, 2, 10);
    doctor.session_id = "aaaaaaaa-1111-4222-8333-444455556666".into();
    let both = ledger(vec![record(7, StepRole::Builder, HOST, 0, 10), doctor]);
    let Decision::Resume(r) = run(&both, StepRole::Doctor, 5, &on(), true) else {
        panic!("expected a resume");
    };
    assert_eq!(r.role, StepRole::Doctor);
    let builder_only = ledger(vec![record(7, StepRole::Builder, HOST, 0, 10)]);
    let Decision::Resume(r) = run(&builder_only, StepRole::Doctor, 5, &on(), true) else {
        panic!("expected a resume");
    };
    assert_eq!(r.role, StepRole::Builder);
}

#[test]
fn roles_that_resume_nothing_run_fresh() {
    assert!(sources(StepRole::Curator).is_empty());
    assert_eq!(
        may_resume(StepRole::Curator, StepRole::Curator),
        Err(Refusal::RoleDoesNotResume)
    );
}

#[test]
fn ttl_cap_host_and_store_each_force_a_fresh_step_with_a_handoff() {
    let cfg = on();
    let l = ledger(vec![record(7, StepRole::Judge, HOST, 0, 10)]);
    // Past the 1 h TTL.
    let d = run(&l, StepRole::Judge, 61, &cfg, true);
    assert_eq!(reason(&d), Some(FreshReason::Expired));
    assert!(matches!(d, Decision::Fresh { handoff: Some(h), .. } if h.contains("#7")));
    // Inside it.
    assert!(matches!(run(&l, StepRole::Judge, 60, &cfg, true), Decision::Resume(_)));
    // Over the context cap.
    let big = ledger(vec![record(7, StepRole::Judge, HOST, 0, cfg.context_cap + 1)]);
    assert_eq!(
        reason(&run(&big, StepRole::Judge, 5, &cfg, true)),
        Some(FreshReason::OverContextCap)
    );
    // Another host's record (same host only).
    let other = ledger(vec![record(7, StepRole::Judge, "host-b", 0, 10)]);
    assert_eq!(
        reason(&run(&other, StepRole::Judge, 5, &cfg, true)),
        Some(FreshReason::OtherHost)
    );
    // A store that cannot be read.
    assert_eq!(
        reason(&run(&l, StepRole::Judge, 5, &cfg, false)),
        Some(FreshReason::StoreUnreachable)
    );
}

#[test]
fn upsert_replaces_the_same_pair_and_prune_drops_the_expired() {
    let mut l = Ledger::default();
    l.upsert(record(7, StepRole::Judge, HOST, 0, 1));
    l.upsert(record(7, StepRole::Judge, HOST, 5, 2));
    l.upsert(record(7, StepRole::Builder, HOST, 1, 3));
    assert_eq!(l.records.len(), 2);
    assert_eq!(
        l.records
            .iter()
            .find(|r| r.role == StepRole::Judge)
            .unwrap()
            .context_size,
        2
    );
    l.prune(at(62), Duration::from_secs(3600));
    assert_eq!(
        l.records.len(),
        1,
        "the builder record (ended at +1) is past 1 h at +62, the judge (+5) is not"
    );
}

#[test]
fn the_ledger_round_trips_through_its_file() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load(dir.path()).records.is_empty());
    let l = ledger(vec![record(7, StepRole::Judge, HOST, 0, 10)]);
    save(dir.path(), &l).unwrap();
    assert_eq!(load(dir.path()), l);
}

#[test]
fn a_noted_session_is_taken_once() {
    let root = Path::new("/tmp/session-ledger-note-test");
    note_session(
        root,
        "step-1",
        NotedSession {
            session_id: SID.into(),
            resumed: false,
        },
    );
    assert_eq!(peek_session(root, "step-1").unwrap().session_id, SID);
    assert_eq!(take_session(root, "step-1").unwrap().session_id, SID);
    assert!(take_session(root, "step-1").is_none());
}

#[test]
fn transcript_size_is_read_from_the_projects_tree() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("projects").join("-repo");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join(format!("{SID}.jsonl")), b"12345").unwrap();
    assert_eq!(claude_transcript_size(dir.path(), SID), 5);
    assert_eq!(claude_transcript_size(dir.path(), "missing"), 0);
}

#[test]
fn the_resume_prompt_names_the_role_and_item() {
    let r = record(7, StepRole::Judge, HOST, 0, 10);
    let p = resume_prompt(&r, StepRole::Judge);
    assert!(p.contains("#7") && p.contains("judge"));
}

#[test]
fn a_seat_stored_claude_record_resumes_and_an_unreachable_pin_runs_fresh() {
    let cfg = on();
    let mut seat = record(7, StepRole::Judge, HOST, 0, 10);
    seat.account = Some("beta".into());
    seat.session_store = Some("/seats/beta/home".into());
    let seats = ledger(vec![seat]);
    // The launch pins the seat (#14981), so a reachable seat store resumes...
    assert_eq!(reason(&run(&seats, StepRole::Judge, 5, &cfg, true)), None);
    // ...and one that cannot be reached (store gone, or the pinned account
    // unusable, which `decide_for` folds into `live_size`) is Fresh.
    assert_eq!(
        reason(&run(&seats, StepRole::Judge, 5, &cfg, false)),
        Some(FreshReason::StoreUnreachable)
    );
    // A host-stored record still resumes.
    let host = ledger(vec![record(7, StepRole::Judge, HOST, 0, 10)]);
    assert_eq!(reason(&run(&host, StepRole::Judge, 5, &cfg, true)), None);
}

#[test]
#[serial_test::serial]
fn the_pinned_account_must_be_selectable_for_the_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".loom").join("tokens");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("beta.token"), "key-beta").unwrap();
    let mut seat = record(7, StepRole::Judge, HOST, 0, 10);
    seat.account = Some("beta".into());
    let _env = crate::tokens_pool::paths::SHARED_TOKENS_DIR_ENV;
    let prior = std::env::var_os(_env);
    std::env::set_var(_env, "");
    assert!(claude_account_usable(tmp.path(), &seat));
    seat.account = Some("gone".into());
    assert!(!claude_account_usable(tmp.path(), &seat));
    // A host-stored record has no account to pin.
    seat.account = None;
    assert!(claude_account_usable(tmp.path(), &seat));
    match prior {
        Some(v) => std::env::set_var(_env, v),
        None => std::env::remove_var(_env),
    }
}

#[test]
fn claude_session_is_located_in_the_host_dir_or_the_seat_that_wrote_it() {
    let tmp = tempfile::tempdir().unwrap();
    let host = tmp.path().join("host");
    let seats = tmp.path().join("seats");
    let write = |base: &Path, body: &str| {
        let dir = base.join("projects").join("-w");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("abc.jsonl"), body).unwrap();
    };
    // Seat `beta` is adopted and holds the transcript; `alpha` is not a seat.
    for name in ["alpha", "beta"] {
        std::fs::create_dir_all(seats.join(name)).unwrap();
    }
    std::fs::write(seats.join("beta/.session-managed.json"), "{}").unwrap();
    write(&seats.join("beta/home"), "12345");
    write(&seats.join("alpha/home"), "ignored");

    let seat = locate_claude_session(Some(&host), Some(&seats), "abc");
    assert_eq!(seat.account.as_deref(), Some("beta"));
    assert_eq!(seat.store, Some(seats.join("beta/home")));
    assert_eq!(seat.size, 5);

    // A transcript on the host wins and records no store (host is the default).
    write(&host, "123");
    let on_host = locate_claude_session(Some(&host), Some(&seats), "abc");
    assert_eq!((on_host.store, on_host.account, on_host.size), (None, None, 3));

    assert_eq!(
        locate_claude_session(Some(&host), Some(&seats), "missing"),
        LocatedSession::default()
    );
}

#[test]
#[serial_test::serial(loom_config_env)]
fn config_load_resolves_effective_tiers_and_env_override() {
    use crate::env_test_support::EnvGuard;

    let tmp = tempfile::tempdir().unwrap();
    let defaults_file = tmp.path().join("defaults.json");
    std::fs::write(
        &defaults_file,
        r#"{"autonomous":{"stepSessionResume":{"enabled":false,"ttlSecs":900,"contextCapBytes":4096}}}"#,
    )
    .unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join(".loom")).unwrap();
    std::fs::create_dir_all(ws.join(".loom-local")).unwrap();

    let _env =
        EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults_file).and_set(ENABLED_ENV, None);

    // Machine defaults alone.
    let c = Config::load(&ws);
    assert!(!c.enabled);
    assert_eq!((c.ttl, c.context_cap), (Duration::from_secs(900), 4096));

    // Repo `.loom/config.json` overrides machine defaults.
    std::fs::write(
        ws.join(".loom/config.json"),
        r#"{"autonomous":{"stepSessionResume":{"enabled":false,"ttlSecs":1200}}}"#,
    )
    .unwrap();
    let c = Config::load(&ws);
    assert!(!c.enabled);
    assert_eq!((c.ttl, c.context_cap), (Duration::from_secs(1200), 4096));

    // `.loom-local/fleet-repo.json` (where `fleet.yml` `repos[].config` renders)
    // overrides `.loom/config.json`.
    std::fs::write(
        ws.join(".loom-local/fleet-repo.json"),
        r#"{"autonomous":{"stepSessionResume":{"enabled":true,"contextCapBytes":1048576}}}"#,
    )
    .unwrap();
    let c = Config::load(&ws);
    assert!(c.enabled);
    assert_eq!((c.ttl, c.context_cap), (Duration::from_secs(1200), 1_048_576));

    // `.loom-local/local.json` overrides `.loom-local/fleet-repo.json`.
    std::fs::write(
        ws.join(".loom-local/local.json"),
        r#"{"autonomous":{"stepSessionResume":{"ttlSecs":300}}}"#,
    )
    .unwrap();
    let c = Config::load(&ws);
    assert!(c.enabled);
    assert_eq!((c.ttl, c.context_cap), (Duration::from_secs(300), 1_048_576));

    // `LOOM_STEP_SESSION_RESUME` env override still wins on top.
    let _off = EnvGuard::set(ENABLED_ENV, "0");
    assert!(!Config::load(&ws).enabled);
    drop(_off);
    std::fs::write(
        ws.join(".loom-local/local.json"),
        r#"{"autonomous":{"stepSessionResume":{"enabled":false,"ttlSecs":300}}}"#,
    )
    .unwrap();
    let _on = EnvGuard::set(ENABLED_ENV, "true");
    assert!(Config::load(&ws).enabled);
}

#[test]
fn session_record_deserializes_legacy_entries_and_round_trips_container_and_sandbox() {
    let legacy = serde_json::json!({
        "item": 7,
        "role": "judge",
        "host": "host-a",
        "runtime": "claude",
        "session_id": SID,
        "ended_at": "2026-10-16T12:00:00Z",
        "context_size": 128
    });
    let parsed: SessionRecord = serde_json::from_value(legacy).unwrap();
    assert_eq!((parsed.container.as_deref(), parsed.sandbox.as_deref()), (None, None));
    let minimal_json = serde_json::to_value(&parsed).unwrap();
    assert!(minimal_json.get("container").is_none());
    assert!(minimal_json.get("sandbox").is_none());

    let mut codex = parsed;
    codex.runtime = "codex".into();
    codex.account = Some("seat01".into());
    codex.session_store = Some("/profiles/seat01".into());
    codex.container = Some("loom-codex-session-seat01".into());
    codex.sandbox = Some("danger-full-access".into());
    let round_trip: SessionRecord =
        serde_json::from_str(&serde_json::to_string(&codex).unwrap()).unwrap();
    assert_eq!(round_trip, codex);
}

#[test]
#[serial_test::serial(loom_config_env)]
fn builder_step_links_its_session_to_opened_pr_for_doctor_but_never_judge() {
    use crate::env_test_support::EnvGuard;

    let tmp = tempfile::tempdir().unwrap();
    let defaults_file = tmp.path().join("defaults.json");
    std::fs::write(&defaults_file, "{}").unwrap();
    let claude_home = tmp.path().join("claude-home");
    let proj = claude_home.join("projects").join("-repo");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join(format!("{SID}.jsonl")), b"1234567").unwrap();

    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join(".loom-local")).unwrap();
    std::fs::write(
        ws.join(".loom-local/fleet-repo.json"),
        r#"{"autonomous":{"stepSessionResume":{"enabled":true}}}"#,
    )
    .unwrap();

    let _env = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults_file)
        .and_set("CLAUDE_CONFIG_DIR", Some(claude_home.as_os_str()))
        .and_set("LOOM_CLAUDE_SEAT_ROOT", Some(tmp.path().join("no-seats").as_os_str()))
        .and_set(ENABLED_ENV, None);

    note_session(
        &ws,
        "step-builder-10-1",
        NotedSession {
            session_id: SID.into(),
            resumed: false,
        },
    );
    let now = Utc::now();
    settle_step_session(&ws, "step-builder-10-1", 10, StepRole::Builder, Some(25), now);

    let saved = load(&ws);
    assert_eq!(saved.records.len(), 2);
    assert!(saved
        .records
        .iter()
        .any(|r| r.item == 10 && r.role == StepRole::Builder && r.context_size == 7));
    assert!(saved
        .records
        .iter()
        .any(|r| r.item == 25 && r.role == StepRole::Builder && r.context_size == 7));

    // Doctor on PR #25 finds and resumes Builder's session!
    let Decision::Resume(resumed) = decide_for(&ws, 25, StepRole::Doctor) else {
        panic!("expected Doctor on PR #25 to resume Builder's session");
    };
    assert_eq!((resumed.role, resumed.session_id.as_str()), (StepRole::Builder, SID));

    // Builder retry on issue #10 also resumes Builder's session.
    assert!(matches!(decide_for(&ws, 10, StepRole::Builder), Decision::Resume(_)));

    // Judge on PR #25 never inherits the author's context.
    assert_eq!(reason(&decide_for(&ws, 25, StepRole::Judge)), Some(FreshReason::NoRecord));

    // The issue alias must see growth in the same Claude transcript.
    std::fs::File::options()
        .write(true)
        .open(proj.join(format!("{SID}.jsonl")))
        .unwrap()
        .set_len(DEFAULT_CONTEXT_CAP + 1)
        .unwrap();
    assert_eq!(
        reason(&decide_for(&ws, 10, StepRole::Builder)),
        Some(FreshReason::OverContextCap)
    );
}

#[test]
#[serial_test::serial]
#[serial_test::serial(loom_config_env)]
fn builder_retry_checks_the_live_rollout_after_doctor_continues_the_session() {
    use crate::roll_pause::resume::CapturedHandle;
    let _env = crate::env_test_support::EnvGuard::set(ENABLED_ENV, "1")
        .and_set("LOOM_SHARED_ACCOUNTS_ROOT", Some("".as_ref()));
    let ws = tempfile::tempdir().unwrap();
    let profiles = tempfile::tempdir().unwrap();
    let _profiles = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let home = profiles.path().join("builder");
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(home.join("auth.json"), "{}").unwrap();
    let rollout = sessions.join(format!("rollout-test-{SID}.jsonl"));
    std::fs::write(&rollout, "{}").unwrap();
    let handle = CapturedHandle {
        runtime: "codex".into(),
        session_id: SID.into(),
        session_store: Some(home.display().to_string()),
        account: None,
        container: None,
        sandbox: Some("workspace-write".into()),
        cwd: None,
        captured_at: Utc::now().to_rfc3339(),
    };
    let root = ws.path();
    record_codex_ended(root, 10, StepRole::Builder, &handle, Some(25), Utc::now());
    // A capture without a name still pins the one account owning its home.
    assert!(matches!(
        decide_for(root, 25, StepRole::Doctor),
        Decision::Resume(r) if r.account.as_deref() == Some("builder")
    ));
    let file = std::fs::File::options().write(true).open(&rollout).unwrap();
    file.set_len(DEFAULT_CONTEXT_CAP).unwrap();
    assert!(matches!(decide_for(root, 10, StepRole::Builder), Decision::Resume(_)));
    file.set_len(DEFAULT_CONTEXT_CAP + 1).unwrap();
    record_codex_ended(root, 25, StepRole::Doctor, &handle, None, Utc::now());
    for (item, role) in [(25, StepRole::Doctor), (10, StepRole::Builder)] {
        let decision = decide_for(root, item, role);
        assert_eq!(reason(&decision), Some(FreshReason::OverContextCap), "{role}");
        assert!(matches!(
            decision,
            Decision::Fresh {
                handoff: Some(_),
                ..
            }
        ));
    }
}

#[test]
#[serial_test::serial]
#[serial_test::serial(loom_config_env)]
fn codex_handle_settles_into_ledger_measures_rollout_and_checks_seat_health() {
    use crate::env_test_support::EnvGuard;
    use crate::roll_pause::resume::CapturedHandle;
    use crate::tokens_pool::{
        account_registry::{AccountId, AccountProvider},
        health::{record_terminal_at, TerminalClassification},
        profile_root_env::ProfileRootEnv,
        session_lifecycle::liveness,
        session_state::SessionState,
    };

    const CODEX_SID: &str = "019b0000-0000-7000-8000-000000000042";

    let tmp = tempfile::tempdir().unwrap();
    let defaults_file = tmp.path().join("defaults.json");
    std::fs::write(&defaults_file, "{}").unwrap();
    let profiles = tmp.path().join("codex-profiles");
    let seat_dir = profiles.join("seat01");
    let rollout_dir = seat_dir.join("sessions/2026/12/31");
    std::fs::create_dir_all(&rollout_dir).unwrap();
    std::fs::write(seat_dir.join("auth.json"), "{}").unwrap();
    let rollout_body = b"{\"type\":\"session_meta\"}\n{\"type\":\"turn\"}\n";
    std::fs::write(
        rollout_dir.join(format!("rollout-2026-12-31T10-00-00-{CODEX_SID}.jsonl")),
        rollout_body,
    )
    .unwrap();
    // Mark seat01 session-managed so we can verify down-container handling too.
    std::fs::write(seat_dir.join(".session-managed.json"), "{}").unwrap();

    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join(".loom")).unwrap();
    std::fs::create_dir_all(ws.join(".loom-local")).unwrap();
    std::fs::write(
        ws.join(".loom-local/fleet-repo.json"),
        r#"{"autonomous":{"stepSessionResume":{"enabled":true}}}"#,
    )
    .unwrap();
    std::fs::write(
        ws.join(".loom/accounts.json"),
        r#"{"version":1,"accounts":[{"provider":"codex","name":"seat01","credential_kind":"codex_home","credential_reference":"seat01","enabled":true}]}"#,
    )
    .unwrap();

    let _profile_root = ProfileRootEnv::set(&profiles);
    let _env =
        EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults_file).and_set(ENABLED_ENV, None);

    // Write the live-captured Codex handle in the step's pause-state directory.
    let sweep_id = "step-builder-11-1";
    let handle_path = codex_handle_path(&ws, sweep_id).unwrap();
    std::fs::create_dir_all(handle_path.parent().unwrap()).unwrap();
    std::fs::write(
        &handle_path,
        serde_json::to_vec(&CapturedHandle {
            runtime: "codex".into(),
            session_id: CODEX_SID.into(),
            session_store: Some(seat_dir.display().to_string()),
            account: Some("seat01".into()),
            container: Some("loom-codex-session-seat01".into()),
            sandbox: Some("danger-full-access".into()),
            cwd: None,
            captured_at: "2026-12-31T10:00:10Z".into(),
        })
        .unwrap(),
    )
    .unwrap();

    settle_step_session(&ws, sweep_id, 11, StepRole::Builder, Some(26), Utc::now());

    let saved = load(&ws);
    assert_eq!(saved.records.len(), 2);
    let pr_rec = saved.records.iter().find(|r| r.item == 26).unwrap();
    assert_eq!(pr_rec.runtime, "codex");
    assert_eq!(pr_rec.session_id, CODEX_SID);
    assert_eq!(pr_rec.account.as_deref(), Some("seat01"));
    assert_eq!(pr_rec.container.as_deref(), Some("loom-codex-session-seat01"));
    assert_eq!(pr_rec.sandbox.as_deref(), Some("danger-full-access"));
    assert_eq!(pr_rec.context_size, u64::try_from(rollout_body.len()).unwrap());

    // Healthy seat + running container (or unobservably none): Doctor on PR #26 resumes!
    let Decision::Resume(resumed) = decide_for(&ws, 26, StepRole::Doctor) else {
        panic!("expected Codex session to resume for Doctor on PR #26");
    };
    assert_eq!(resumed.container.as_deref(), Some("loom-codex-session-seat01"));
    assert_eq!(resumed.sandbox.as_deref(), Some("danger-full-access"));

    let mut unnamed = saved.clone();
    for record in &mut unnamed.records {
        record.account = None;
    }
    save(&ws, &unnamed).unwrap();
    let decide = || decide_for(&ws, 26, StepRole::Doctor);
    assert!(matches!(decide(), Decision::Resume(r) if r.account.as_deref() == Some("seat01")));
    // A registry alias for the same home makes the identity ambiguous.
    let registry = ws.join(".loom/accounts.json");
    let original = std::fs::read(&registry).unwrap();
    let mut aliases: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let mut alias = aliases["accounts"][0].clone();
    alias["name"] = "alias".into();
    aliases["accounts"].as_array_mut().unwrap().push(alias);
    std::fs::write(&registry, aliases.to_string()).unwrap();
    assert_eq!(reason(&decide()), Some(FreshReason::StoreUnreachable));
    std::fs::write(&registry, original).unwrap();

    // Session containers mount the profile from this host. Losing either
    // the entire tree or just the rollout must prevent a resume.
    let sessions = seat_dir.join("sessions");
    let moved = seat_dir.join("moved");
    let mut host = saved.clone();
    for record in &mut host.records {
        record.container = None;
    }
    let rollout = rollout_dir.join(format!("rollout-2026-12-31T10-00-00-{CODEX_SID}.jsonl"));
    for ledger in [&host, &saved] {
        save(&ws, ledger).unwrap();
        for missing in [&sessions, &rollout] {
            std::fs::rename(missing, &moved).unwrap();
            let d = decide_for(&ws, 26, StepRole::Doctor);
            assert_eq!(reason(&d), Some(FreshReason::StoreUnreachable));
            assert!(matches!(d, Decision::Fresh { handoff: Some(h), .. } if h.contains("#26")));
            std::fs::rename(&moved, missing).unwrap();
            assert!(matches!(decide_for(&ws, 26, StepRole::Doctor), Decision::Resume(_)));
        }
    }

    // A nameless capture must pass the same liveness and health checks.
    let assert_unreachable = || {
        for ledger in [&saved, &unnamed] {
            save(&ws, ledger).unwrap();
            let d = decide();
            assert_eq!(reason(&d), Some(FreshReason::StoreUnreachable));
            assert!(matches!(d, Decision::Fresh { handoff: Some(h), .. } if h.contains("#26")));
        }
    };
    // Session container down -> fail-safe Fresh(StoreUnreachable) with handoff.
    {
        let _down = liveness::test_support::set(liveness::test_support::states(&[(
            "seat01",
            SessionState::Missing,
        )]));
        assert_unreachable();
    }

    // Account exhausted in health snapshot -> fail-safe Fresh(StoreUnreachable) with handoff.
    let now_secs = crate::script_helpers::now_epoch_secs();
    record_terminal_at(
        &ws,
        &AccountId {
            provider: AccountProvider::Codex,
            name: "seat01".into(),
        },
        TerminalClassification::TokenExhausted,
        "test",
        now_secs,
    )
    .unwrap();
    assert_unreachable();
}
