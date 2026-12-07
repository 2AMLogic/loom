//! #16652: `loom.runtime.session_id` and `loom.runtime.session_store` on
//! `loom.role_attempt` and `loom.runtime.run` spans.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use rusqlite::Connection;

use super::*;
use crate::observability::lifecycle::{
    attributes, child_exited_with_evidence, finish_execution_observing_with_evidence,
    role_child_exited_with_evidence, role_child_spawned, role_command, role_invocation,
    role_note_session_evidence, RoleSlot, StepEndObserved, ROLE_CONTEXT,
};
use crate::role_runner::RoleTickOutcome;
use crate::telemetry::trace::{
    journal::Journal, store::TraceStore, SpanName, SpanRecord, SpanStatus, TraceAttributes,
    TraceContext,
};
use crate::tokens_pool::opencode_db_env::OpencodeDbEnv;

const CLAUDE_UUID: &str = "823a1f28-c723-4ee6-9524-1295b54dc71d";
const CODEX_UUID: &str = "019b1234-5678-7000-8000-000000000001";
const OPENCODE_ID: &str = "ses_role_session_fixture";

const COLLECTOR_CONFIG: &str =
    include_str!("../../../../../defaults/observability/collector/config.yaml");

fn span_keep_keys() -> BTreeSet<String> {
    let mut current = "";
    let mut keys = BTreeSet::new();
    for line in COLLECTOR_CONFIG.lines() {
        let trimmed = line.trim();
        if let Some(ctx) = trimmed.strip_prefix("- context:") {
            current = ctx.trim();
            continue;
        }
        if current == "span" && trimmed.contains("keep_keys(") {
            let mut rest = trimmed;
            while let Some(start) = rest.find('"') {
                rest = &rest[start + 1..];
                let Some(end) = rest.find('"') else { break };
                keys.insert(rest[..end].to_owned());
                rest = &rest[end + 1..];
            }
        }
    }
    keys
}

fn traced_root() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("loom-role-session-")
        .tempdir()
        .unwrap();
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::write(
        dir.path().join(".loom/config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
    )
    .unwrap();
    dir
}

fn drained(root: &Path, execution: &str) -> Vec<SpanRecord> {
    let store = TraceStore::new(root);
    let journal = Journal::for_context(&store.path(root, execution));
    let mut spans = Vec::new();
    journal
        .drain(|s| {
            spans.push(s);
            Ok(())
        })
        .unwrap();
    spans
}

fn seed_opencode_db(db_path: &Path, session_ids: &[&str]) {
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch("CREATE TABLE session (id TEXT PRIMARY KEY);")
        .unwrap();
    for id in session_ids {
        conn.execute("INSERT INTO session (id) VALUES (?1)", [id])
            .unwrap();
    }
}

#[test]
fn session_keys_survive_daemon_allowlist_and_collector_keep_keys() {
    let mut raw = TraceAttributes::new();
    RuntimeSession::new(OPENCODE_ID, "opencode-db:1.18.31")
        .unwrap()
        .stamp(&mut raw);
    let now = chrono::Utc::now();
    let span = SpanRecord {
        context: TraceContext::derived("test", &["allowlist", "role-session"]),
        parent_span_id: None,
        name: SpanName::RoleAttempt,
        started_at: now,
        ended_at: now,
        status: SpanStatus::Ok,
        attributes: raw.clone(),
        events: Vec::new(),
        links: Vec::new(),
    };
    let bounded = span.bounded().attributes;
    for key in KEYS {
        assert_eq!(bounded.get(key), raw.get(key), "daemon allowlist dropped {key}");
    }
    let keep = span_keep_keys();
    for key in KEYS {
        assert!(keep.contains(key), "collector span keep_keys lacks {key}");
    }
}

#[test]
fn claude_requires_confirmed_transcript_file_and_classifies_host_or_seat() {
    let tmp = tempfile::tempdir().unwrap();
    let host_dir = tmp.path().join("claude-host");
    let seat_root = tmp.path().join("claude-seats");

    // Assigned UUID with no transcript file on disk (preflight refusal) -> None.
    assert_eq!(
        locate_claude_session_store(CLAUDE_UUID, Some(&host_dir), Some(&seat_root), None),
        None
    );

    // Stage transcript in a persistent seat home -> claude-seat:<name>.
    let seat_dir = seat_root.join("seat-alpha");
    let seat_proj = seat_dir.join("home").join("projects").join("-repo");
    std::fs::create_dir_all(&seat_proj).unwrap();
    std::fs::write(seat_dir.join(".session-managed.json"), b"{}").unwrap();
    std::fs::write(seat_proj.join(format!("{CLAUDE_UUID}.jsonl")), b"{}\n").unwrap();
    assert_eq!(
        locate_claude_session_store(CLAUDE_UUID, Some(&host_dir), Some(&seat_root), None)
            .as_deref(),
        Some("claude-seat:seat-alpha")
    );

    // Stage transcript under host CLAUDE_CONFIG_DIR -> claude-projects.
    let host_proj = host_dir.join("projects").join("-repo");
    std::fs::create_dir_all(&host_proj).unwrap();
    std::fs::write(host_proj.join(format!("{CLAUDE_UUID}.jsonl")), b"{}\n").unwrap();
    // The same UUID in both stores: only the launch's own account decides.
    assert_eq!(
        locate_claude_session_store(CLAUDE_UUID, Some(&host_dir), Some(&seat_root), None),
        None,
        "a launch that cannot tell duplicate stores apart leaves the pair unset"
    );
    assert_eq!(
        locate_claude_session_store(
            CLAUDE_UUID,
            Some(&host_dir),
            Some(&seat_root),
            Some("seat-alpha")
        )
        .as_deref(),
        Some("claude-seat:seat-alpha")
    );
    assert_eq!(
        locate_claude_session_store(
            CLAUDE_UUID,
            Some(&host_dir),
            Some(&seat_root),
            Some("agent-7")
        )
        .as_deref(),
        Some("claude-projects")
    );
}

#[test]
#[serial_test::serial]
fn bound_claude_resume_uses_the_launcher_drawn_account() {
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("host");
    let seats = dir.path().join("seats");
    let _host = crate::env_test_support::EnvGuard::set("CLAUDE_CONFIG_DIR", &host);
    let _seats = crate::env_test_support::EnvGuard::set("LOOM_CLAUDE_SEAT_ROOT", &seats);
    let seat = seats.join("seat-alpha");
    let seat_project = seat.join("home/projects/-repo");
    let host_project = host.join("projects/-repo");
    std::fs::create_dir_all(&seat_project).unwrap();
    std::fs::create_dir_all(&host_project).unwrap();
    std::fs::write(seat.join(".session-managed.json"), b"{}").unwrap();
    let filename = format!("{CLAUDE_UUID}.jsonl");
    std::fs::write(host_project.join(&filename), b"{}\n").unwrap();

    let journal = Journal::from_path(dir.path().join("trace.jsonl"));
    for (name, attrs, hint) in [
        (
            SpanName::RuntimeRun,
            attributes(&[("loom.runtime", "claude"), ("llm.account", "seat-alpha")]),
            None,
        ),
        (
            SpanName::RoleAttempt,
            TraceAttributes::new(),
            Some(StoreHint::ClaudeAccount("seat-alpha".into())),
        ),
    ] {
        let span = journal
            .start(TraceContext::root(true), None, name, chrono::Utc::now(), attrs)
            .unwrap();
        // The launcher logs the draw before binding. The pinned adapter skips
        // its draw and emits CLI_START. A childless attempt carries the pin
        // in the binding itself because it has no run attributes.
        let mut log = b"# LOOM_ACCOUNT name=seat-alpha\n".to_vec();
        write_binding(&mut log, &span.record.context, hint).unwrap();
        log.extend_from_slice(b"# LOOM_CLI_START runtime=claude\n");
        let evidence = LaunchSessionEvidence {
            runtime: Some("claude"),
            log_region: Some(std::str::from_utf8(&log).unwrap()),
            claude_session_id: Some(CLAUDE_UUID),
            claude_resumed: true,
            ..Default::default()
        };
        let session = || bind(&evidence, std::slice::from_ref(&span), None).map(|b| b.session);
        assert_eq!(session(), None, "a transcript only on the host cannot confirm a seat launch");
        let seat_file = seat_project.join(&filename);
        std::fs::write(&seat_file, b"{}\n").unwrap();
        assert_eq!(session(), RuntimeSession::new(CLAUDE_UUID, "claude-seat:seat-alpha"));
        std::fs::remove_file(seat_file).unwrap();
    }
}

#[test]
#[serial_test::serial]
fn claude_resumed_session_requires_cli_start_in_launch_output() {
    let tmp = tempfile::tempdir().unwrap();
    let host_proj = tmp.path().join("projects").join("-repo");
    std::fs::create_dir_all(&host_proj).unwrap();
    std::fs::write(host_proj.join(format!("{CLAUDE_UUID}.jsonl")), b"{}\n").unwrap();
    let _guard = crate::env_test_support::EnvGuard::set("CLAUDE_CONFIG_DIR", tmp.path());

    // Preflight refusal on a resume: file already existed, but no LOOM_CLI_START.
    let refused = LaunchSessionEvidence {
        runtime: Some("claude"),
        log_region: Some("spawn-claude: preflight refused (exit 78)\n"),
        claude_session_id: Some(CLAUDE_UUID),
        claude_resumed: true,
        ..Default::default()
    };
    assert_eq!(resolve(&refused), None);
    assert_eq!(
        resolve(&LaunchSessionEvidence {
            log_region: None,
            ..refused.clone()
        }),
        None
    );
    assert_eq!(
        resolve(&LaunchSessionEvidence {
            log_region: Some("# LOOM_CLI_START_FAILED runtime=claude"),
            ..refused
        }),
        None
    );

    // Confirmed resume: LOOM_CLI_START runtime=claude present + transcript exists.
    let started = LaunchSessionEvidence {
        runtime: Some("claude"),
        log_region: Some("# LOOM_CLI_START runtime=claude\n"),
        claude_session_id: Some(CLAUDE_UUID),
        claude_resumed: true,
        ..Default::default()
    };
    assert_eq!(resolve(&started), RuntimeSession::new(CLAUDE_UUID, "claude-projects"));
}

#[test]
#[serial_test::serial]
fn codex_resolves_banner_and_profile_from_span_log_or_ambient_home() {
    let log = format!(
        "# LOOM_RUNTIME_RESOLVED codex\n\
         # LOOM_ACCOUNT name=agent-5\n\
         # LOOM_CLI_START runtime=codex\n\
         OpenAI Codex v0.173.0\n\
         session id: {CODEX_UUID}\n"
    );
    let ev = LaunchSessionEvidence {
        runtime: Some("codex"),
        log_region: Some(&log),
        ..Default::default()
    };
    assert_eq!(resolve(&ev), RuntimeSession::new(CODEX_UUID, "codex-profile:agent-5"));

    // Span attribute `loom.codex.account` supplies profile when log lacks marker.
    let bare_log = format!("session id: {CODEX_UUID}\n");
    let mut run_attrs = TraceAttributes::new();
    run_attrs.insert("loom.runtime".into(), "codex".into());
    run_attrs.insert("loom.codex.account".into(), "agent-11".into());
    let ev_span = LaunchSessionEvidence {
        log_region: Some(&bare_log),
        ..Default::default()
    };
    assert_eq!(
        resolve_with_run_attributes(&ev_span, &run_attrs),
        RuntimeSession::new(CODEX_UUID, "codex-profile:agent-11")
    );

    // Ambient ~/.codex (no profile) -> codex-sessions.
    assert_eq!(
        classify_codex_store(None, Some(&dirs::home_dir().unwrap().join(".codex")), None)
            .as_deref(),
        Some("codex-sessions")
    );
    assert_eq!(
        classify_codex_store(
            None,
            Some(Path::new("/home/u/.loom/codex-profiles/agent-3")),
            Some(Path::new("/home/u/.loom/codex-profiles"))
        )
        .as_deref(),
        Some("codex-profile:agent-3")
    );

    // Preflight refusal (no banner, no handle) -> None.
    let refused = LaunchSessionEvidence {
        runtime: Some("codex"),
        log_region: Some("spawn-codex: preflight failed\n"),
        codex_account: Some("agent-5"),
        ..Default::default()
    };
    assert_eq!(resolve(&refused), None);
}

#[test]
fn codex_rejects_a_truncated_banner() {
    let ev = LaunchSessionEvidence {
        runtime: Some("codex"),
        log_region: Some("session id: 019b1234"),
        ..Default::default()
    };
    assert_eq!(resolve(&ev), None);
}

#[test]
#[serial_test::serial]
fn codex_uses_the_actual_store_when_the_adapter_names_the_home() {
    let home = dirs::home_dir().unwrap().join(".codex");
    let log = format!("# LOOM_ACCOUNT name=.codex\nsession id: {CODEX_UUID}");
    let ev = LaunchSessionEvidence {
        runtime: Some("codex"),
        log_region: Some(&log),
        codex_home: Some(&home),
        ..Default::default()
    };
    assert_eq!(resolve(&ev), RuntimeSession::new(CODEX_UUID, "codex-sessions"));
    assert_eq!(
        resolve(&LaunchSessionEvidence {
            codex_home: None,
            ..ev
        }),
        RuntimeSession::new(CODEX_UUID, "codex-sessions")
    );
    assert_eq!(
        classify_codex_store(
            Some("alias"),
            Some(Path::new("/profiles/agent-3")),
            Some(Path::new("/profiles"))
        )
        .as_deref(),
        Some("codex-profile:agent-3")
    );
}

#[test]
#[serial_test::serial]
fn opencode_locates_matching_db_and_classifies_store_without_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let _home = crate::env_test_support::EnvGuard::set("HOME", tmp.path());
    let managed_db = tmp
        .path()
        .join(".loom/opt/opencode-1.18.31/xdg/data/opencode/opencode.db");
    let seat_root = tmp.path().join("opencode-seats");
    let seat_db = seat_root.join("seat-beta/data/opencode/opencode.db");
    let xdg_db = tmp.path().join(".local/share/opencode/opencode.db");

    seed_opencode_db(&managed_db, &[OPENCODE_ID]);
    seed_opencode_db(&seat_db, &["ses_seat_only"]);
    seed_opencode_db(&xdg_db, &["ses_xdg_only"]);

    let candidates = [managed_db, seat_db, xdg_db];
    assert_eq!(
        locate_opencode_session_store(OPENCODE_ID, &candidates, Some(&seat_root), None).as_deref(),
        Some("opencode-db:1.18.31")
    );
    // The same row in the versioned store and the seat store: the launch's
    // seat pins the lookup, and an unpinned launch leaves the pair unset.
    Connection::open(&candidates[1])
        .unwrap()
        .execute("INSERT INTO session (id) VALUES (?1)", [OPENCODE_ID])
        .unwrap();
    assert_eq!(
        locate_opencode_session_store(OPENCODE_ID, &candidates, Some(&seat_root), None),
        None
    );
    assert_eq!(
        locate_opencode_session_store(
            OPENCODE_ID,
            &candidates,
            Some(&seat_root),
            Some("seat-beta")
        )
        .as_deref(),
        Some("opencode-seat:seat-beta")
    );
    assert_eq!(
        locate_opencode_session_store(
            OPENCODE_ID,
            &candidates,
            Some(&seat_root),
            Some("seat-gone")
        ),
        None
    );
    assert_eq!(
        locate_opencode_session_store("ses_seat_only", &candidates, Some(&seat_root), None)
            .as_deref(),
        Some("opencode-seat:seat-beta")
    );
    assert_eq!(
        locate_opencode_session_store("ses_xdg_only", &candidates, Some(&seat_root), None)
            .as_deref(),
        Some("opencode-db")
    );
    assert_eq!(
        locate_opencode_session_store("ses_missing", &candidates, Some(&seat_root), None),
        None
    );
}

#[test]
#[serial_test::serial]
fn seated_opencode_step_close_uses_only_the_database_named_in_the_launch_log() {
    let dir = traced_root();
    let seats = dir.path().join("seats");
    let _home = crate::env_test_support::EnvGuard::set("HOME", dir.path());
    let _seats = crate::env_test_support::EnvGuard::set("LOOM_OPENCODE_SEAT_ROOT", &seats)
        .and_set("XDG_DATA_HOME", Some(dir.path().join("xdg").as_os_str()))
        .and_set("LOOM_NATIVE_TOOLS_DIR", Some(dir.path().join("native").as_os_str()));
    let _db = OpencodeDbEnv::unset();
    let managed_db = dir
        .path()
        .join(".loom/opt/opencode-1.18.31/xdg/data/opencode/opencode.db");
    seed_opencode_db(&managed_db, &[OPENCODE_ID, "ses_only_elsewhere"]);
    seed_opencode_db(&seats.join("seat-beta/data/opencode/opencode.db"), &[OPENCODE_ID]);

    for (id, expected_store) in [
        (OPENCODE_ID, Some("opencode-seat:seat-beta")),
        ("ses_only_elsewhere", None),
    ] {
        let store = TraceStore::new(dir.path());
        let root = store.load_or_create(dir.path(), id).unwrap().context;
        let attempt = Journal::for_context(&store.path(dir.path(), id))
            .start(
                root.child(),
                Some(&root),
                SpanName::RoleAttempt,
                chrono::Utc::now(),
                Default::default(),
            )
            .unwrap();

        // The host writes the binding and route. Only the session event
        // comes from the worker inside the seat, which has no tracing context.
        let mut log = Vec::new();
        crate::worker_spawn::opencode_seat::write_launch_log(
            &mut log,
            "seat-beta",
            Some(&attempt.record.context),
        )
        .unwrap();
        let event = format!("{{\"type\":\"step_finish\",\"sessionID\":\"{id}\"}}\n");
        log.extend_from_slice(event.as_bytes());
        let evidence = LaunchSessionEvidence {
            runtime: Some("opencode"),
            log_region: Some(std::str::from_utf8(&log).unwrap()),
            ..Default::default()
        };
        finish_execution_observing_with_evidence(
            dir.path(),
            id,
            "success",
            Default::default(),
            None,
            Some(&evidence),
        );
        let spans = drained(dir.path(), id);
        let span = spans
            .iter()
            .find(|s| s.context == attempt.record.context)
            .unwrap();
        assert_eq!(span.attributes.get(SESSION_STORE).map(String::as_str), expected_store);
        assert_eq!(span.attributes.get(SESSION_ID).map(String::as_str), expected_store.map(|_| id));
    }
}

#[test]
#[serial_test::serial]
fn opencode_pinned_db_requires_a_known_store_layout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _env = crate::env_test_support::EnvGuard::set("HOME", root)
        .and_set(
            crate::tokens_pool::opencode_seat::SEAT_ROOT_ENV,
            Some(root.join("seats").as_os_str()),
        )
        .and_set("LOOM_NATIVE_TOOLS_DIR", Some(root.join("native").as_os_str()))
        .and_set("XDG_DATA_HOME", Some(root.join("custom-xdg").as_os_str()));
    let log = format!(r#"{{"type":"step_finish","sessionID":"{OPENCODE_ID}"}}"#);
    let evidence = LaunchSessionEvidence {
        runtime: Some("opencode"),
        log_region: Some(&log),
        ..Default::default()
    };
    for (path, store) in [
        ("alternate/opencode-9.9.9/other.db", None),
        ("alternate/opencode-9.9.9/xdg/data/opencode/opencode.db", None),
        ("alternate/other.db", None),
        ("seats/alpha/backup.db", None),
        ("native/backup.db", None),
        ("native/launch/data/opencode/opencode.db", None),
        ("custom-xdg/opencode/opencode.db", None),
        (
            ".loom/opt/opencode-9.9.9/xdg/data/opencode/opencode.db",
            Some("opencode-db:9.9.9"),
        ),
        (".local/share/opencode/opencode.db", Some("opencode-db")),
        ("seats/alpha/data/opencode/opencode.db", Some("opencode-seat:alpha")),
        ("native/ws/launch/data/opencode/opencode.db", Some("opencode-db:ephemeral")),
    ] {
        let db = root.join(path);
        seed_opencode_db(&db, &[OPENCODE_ID]);
        let _pin = OpencodeDbEnv::set(&db);
        assert_eq!(
            resolve(&evidence),
            store.and_then(|label| RuntimeSession::new(OPENCODE_ID, label)),
            "{path}"
        );
    }
}

#[test]
fn region_isolation_prevents_overlapping_or_reused_logs_from_bleeding() {
    let step_log = "\
==== loom-daemon dispatch: 2026-12-03T07:00:00Z sweep_id=step-builder-1-100 issue #1 ====
{\"type\":\"step_finish\",\"sessionID\":\"ses_older\"}
==== loom-daemon dispatch: 2026-12-03T08:00:00Z sweep_id=step-builder-1-200 issue #1 ====
# LOOM_RUNTIME_RESOLVED opencode
{\"type\":\"step_finish\",\"sessionID\":\"ses_current\"}
==== loom-daemon dispatch: 2026-12-03T09:00:00Z sweep_id=step-builder-1-300 issue #1 ====
{\"type\":\"step_finish\",\"sessionID\":\"ses_newer\"}
";
    let isolated = isolate_dispatch_region(step_log, "step-builder-1-200").unwrap();
    assert_eq!(crate::usage_source::native_session_ids(isolated).opencode, vec!["ses_current"]);

    let role_log = "\
==== loom-daemon role_runner: 2026-12-03T07:00:00Z role=judge ====
session id: 019b0000-0000-7000-8000-000000000001
==== loom-daemon role_runner: 2026-12-03T08:00:00Z role=judge ====
session id: 019b0000-0000-7000-8000-000000000002
==== loom-daemon role_runner: 2026-12-03T09:00:00Z role=judge ====
session id: 019b0000-0000-7000-8000-000000000003
";
    let tick = isolate_role_tick_region(role_log, "2026-12-03T08:00:00Z").unwrap();
    assert_eq!(
        crate::usage_source::native_session_ids(tick).codex,
        vec!["019b0000-0000-7000-8000-000000000002"]
    );
}

#[test]
fn dispatch_session_region_requires_an_exact_header_and_stops_at_an_empty_section() {
    let log = concat!(
        "==== loom-daemon dispatch: first sweep_id=A ====\n",
        "==== loom-daemon dispatch: second sweep_id=AB ====\n",
        "last launch used sweep_id=A or sweep_id=C\n",
        "session id: 019b0000-0000-7000-8000-000000000002\n",
    );
    assert_eq!(isolate_dispatch_region(log, "A"), Some(""));
    assert_eq!(isolate_dispatch_region(log, "C"), None);
    assert_eq!(
        isolate_dispatch_region("==== loom-daemon dispatch: first sweep_id=AB ====\n", "A"),
        None
    );
}

#[test]
fn role_session_region_requires_an_exact_header_and_stops_at_an_empty_section() {
    let log = concat!(
        "==== loom-daemon role_runner: first role=judge ====\n",
        "==== loom-daemon role_runner: first-retry role=judge ====\n",
        "the first and missing ticks are over\n",
        "session id: 019b0000-0000-7000-8000-000000000002\n",
    );
    assert_eq!(isolate_role_tick_region(log, "first"), Some(""));
    assert_eq!(isolate_role_tick_region(log, "missing"), None);
    assert_eq!(isolate_role_tick_region(log, "first-ret"), None);
}

#[test]
#[serial_test::serial]
fn guarded_opencode_role_tick_stamps_the_matching_database_on_both_spans() {
    let dir = traced_root();
    let native_root = dir.path().join("guarded-launches");
    let db = native_root.join("workspace/launch/data/opencode/opencode.db");
    seed_opencode_db(&db, &[OPENCODE_ID]);
    let xdg = dir.path().join("xdg");
    seed_opencode_db(&xdg.join("opencode/opencode.db"), &["ses_unrelated"]);
    let _db = OpencodeDbEnv::unset();
    let _env = crate::env_test_support::EnvGuard::clear(&[
        crate::tokens_pool::opencode_seat::SEAT_ROOT_ENV,
    ])
    .and_set("HOME", Some(dir.path().as_os_str()))
    .and_set("XDG_DATA_HOME", Some(xdg.as_os_str()))
    .and_set("LOOM_NATIVE_TOOLS_DIR", Some(native_root.as_os_str()));
    assert_opencode_session_on_both_spans(dir.path(), "opencode-db:ephemeral");
}

#[test]
#[serial_test::serial]
fn role_tick_with_runtime_run_child_stamps_both_spans_identically() {
    let dir = traced_root();
    let _home = crate::env_test_support::EnvGuard::set("HOME", dir.path());
    let db = dir
        .path()
        .join(".loom/opt/opencode-1.18.31/xdg/data/opencode/opencode.db");
    seed_opencode_db(&db, &[OPENCODE_ID]);
    let _pin = OpencodeDbEnv::set(&db);
    assert_opencode_session_on_both_spans(dir.path(), "opencode-db:1.18.31");
}

fn assert_opencode_session_on_both_spans(root: &Path, expected_store: &str) {
    let log = format!(
        "# LOOM_LAUNCH {{\"runtime\":\"opencode\",\"model\":\"gemini-4-neon\"}}\n\
         {{\"type\":\"step_finish\",\"sessionID\":\"{OPENCODE_ID}\"}}\n"
    );
    let (_, trace) = role_invocation(root, "builder", || {
        let mut cmd = Command::new("true");
        role_command(&mut cmd);
        role_child_spawned(std::process::id());
        let run_context = ROLE_CONTEXT.with(|slot| {
            let slot = slot.borrow();
            let Some(RoleSlot::Open(attempt)) = slot.as_ref() else {
                panic!("attempt open");
            };
            attempt
                .child(SpanName::RuntimeRun, attributes(&[("loom.runtime", "opencode")]))
                .unwrap()
                .context()
                .traceparent()
        });
        let log = format!("{SPAN_MARKER}{run_context}\n{log}");
        let ev = LaunchSessionEvidence {
            runtime: Some("opencode"),
            log_region: Some(&log),
            ..Default::default()
        };
        role_child_exited_with_evidence("success", None, Some(&ev));
        RoleTickOutcome::Success
    });

    let trace = trace.unwrap();
    let spans = drained(root, &trace.execution);
    let run = spans
        .iter()
        .find(|s| s.name == SpanName::RuntimeRun)
        .expect("loom.runtime.run present");
    let attempt = spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .expect("loom.role_attempt present");

    assert_eq!(run.attributes.get(SESSION_ID).map(String::as_str), Some(OPENCODE_ID));
    assert_eq!(run.attributes.get(SESSION_STORE).map(String::as_str), Some(expected_store));
    assert_eq!(attempt.attributes.get(SESSION_ID), run.attributes.get(SESSION_ID));
    assert_eq!(attempt.attributes.get(SESSION_STORE), run.attributes.get(SESSION_STORE));
}

#[test]
#[serial_test::serial]
fn role_tick_without_runtime_run_attaches_session_directly_from_launch_evidence() {
    let dir = traced_root();
    let log = format!(
        "# LOOM_ACCOUNT name=agent-9\n\
         session id: {CODEX_UUID}\n"
    );
    let (_, trace) = role_invocation(dir.path(), "judge", || {
        let mut cmd = Command::new("true");
        role_command(&mut cmd);
        let ev = LaunchSessionEvidence {
            runtime: Some("codex"),
            log_region: Some(&log),
            ..Default::default()
        };
        role_child_exited_with_evidence("success", None, Some(&ev));
        RoleTickOutcome::Success
    });

    let trace = trace.unwrap();
    let spans = drained(dir.path(), &trace.execution);
    assert!(!spans.iter().any(|s| s.name == SpanName::RuntimeRun));
    let attempt = spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .expect("loom.role_attempt present");
    assert_eq!(attempt.attributes.get(SESSION_ID).map(String::as_str), Some(CODEX_UUID));
    assert_eq!(
        attempt.attributes.get(SESSION_STORE).map(String::as_str),
        Some("codex-profile:agent-9")
    );
}

#[test]
#[serial_test::serial]
fn role_tick_preflight_refusal_leaves_session_attributes_unset() {
    let dir = traced_root();
    let empty_claude = dir.path().join("claude-empty");
    let _guard = crate::env_test_support::EnvGuard::set("CLAUDE_CONFIG_DIR", &empty_claude);

    let (_, trace) = role_invocation(dir.path(), "curator", || {
        let mut cmd = Command::new("true");
        role_command(&mut cmd);
        role_child_spawned(std::process::id());
        let run_context = ROLE_CONTEXT.with(|slot| {
            let slot = slot.borrow();
            let Some(RoleSlot::Open(attempt)) = slot.as_ref() else {
                panic!("attempt open");
            };
            attempt
                .child(SpanName::RuntimeRun, attributes(&[("loom.runtime", "claude")]))
                .unwrap()
                .context()
                .traceparent()
        });
        let header = format!("{SPAN_MARKER}{run_context}\n");
        let ev = LaunchSessionEvidence {
            runtime: Some("claude"),
            log_region: Some(&header),
            claude_session_id: Some(CLAUDE_UUID),
            ..Default::default()
        };
        role_child_exited_with_evidence("failure", None, Some(&ev));
        RoleTickOutcome::Failure("exit 78".into())
    });

    let trace = trace.unwrap();
    let spans = drained(dir.path(), &trace.execution);
    for span in &spans {
        assert!(
            !span.attributes.contains_key(SESSION_ID),
            "preflight refusal must leave {SESSION_ID} unset on {:?}",
            span.name
        );
        assert!(
            !span.attributes.contains_key(SESSION_STORE),
            "preflight refusal must leave {SESSION_STORE} unset on {:?}",
            span.name
        );
    }
}

#[test]
#[serial_test::serial]
fn timeout_and_adopted_step_close_stamp_active_runtime_run_and_parent_attempt() {
    let dir = traced_root();
    let claude_dir = dir.path().join("claude-cfg");
    let proj = claude_dir.join("projects").join("-repo");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join(format!("{CLAUDE_UUID}.jsonl")), b"{}\n").unwrap();
    let _guard = crate::env_test_support::EnvGuard::set("CLAUDE_CONFIG_DIR", &claude_dir);

    // 1. Role tick timeout: RuntimeRun stays open until finish_execution closes both.
    let (_, trace) = role_invocation(dir.path(), "doctor", || {
        let mut cmd = Command::new("true");
        role_command(&mut cmd);
        let run_context = ROLE_CONTEXT.with(|slot| {
            let slot = slot.borrow();
            let Some(RoleSlot::Open(attempt)) = slot.as_ref() else {
                panic!("attempt open");
            };
            attempt
                .child(SpanName::RuntimeRun, attributes(&[("loom.runtime", "claude")]))
                .unwrap()
                .context()
                .traceparent()
        });
        let header = format!("{SPAN_MARKER}{run_context}\n");
        let ev = LaunchSessionEvidence {
            runtime: Some("claude"),
            log_region: Some(&header),
            claude_session_id: Some(CLAUDE_UUID),
            ..Default::default()
        };
        role_note_session_evidence(&ev);
        RoleTickOutcome::Failure("timed out".into())
    });
    let trace = trace.unwrap();
    let spans = drained(dir.path(), &trace.execution);
    let run = spans
        .iter()
        .find(|s| s.name == SpanName::RuntimeRun)
        .unwrap();
    let attempt = spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap();
    assert_eq!(run.attributes.get(SESSION_ID).map(String::as_str), Some(CLAUDE_UUID));
    assert_eq!(run.attributes.get(SESSION_STORE).map(String::as_str), Some("claude-projects"));
    assert_eq!(attempt.attributes.get(SESSION_ID), run.attributes.get(SESSION_ID));
    assert_eq!(attempt.attributes.get(SESSION_STORE), run.attributes.get(SESSION_STORE));

    // 2. Step execution with child_exited_with_evidence + finish_execution_observing_with_evidence.
    let sweep_id = "step-builder-16652-1000";
    let store = TraceStore::new(dir.path());
    let saved = store.load_or_create(dir.path(), sweep_id).unwrap();
    let root_ctx = saved.context;
    let path = store.path(dir.path(), sweep_id);
    let journal = Journal::for_context(&path);
    let _sweep = journal
        .start(
            root_ctx.clone(),
            None,
            SpanName::Sweep,
            chrono::Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    journal.set_owner(&root_ctx, std::process::id()).unwrap();
    let phase = journal
        .start(
            root_ctx.child(),
            Some(&root_ctx),
            SpanName::Phase,
            chrono::Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let attempt = journal
        .start(
            phase.record.context.child(),
            Some(&phase.record.context),
            SpanName::RoleAttempt,
            chrono::Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let run = journal
        .start(
            attempt.record.context.child(),
            Some(&attempt.record.context),
            SpanName::RuntimeRun,
            chrono::Utc::now(),
            attributes(&[("loom.runtime", "claude")]),
        )
        .unwrap();

    let ev = LaunchSessionEvidence {
        runtime: Some("claude"),
        claude_session_id: Some(CLAUDE_UUID),
        ..Default::default()
    };
    let header = format!("{SPAN_MARKER}{}\n", run.record.context.traceparent());
    let ev = LaunchSessionEvidence {
        log_region: Some(&header),
        ..ev
    };
    child_exited_with_evidence(dir.path(), sweep_id, "success", None, Some(&ev));
    let step_end = StepEndObserved {
        result: "success".into(),
        runtime: Some("claude".into()),
    };
    finish_execution_observing_with_evidence(
        dir.path(),
        sweep_id,
        "success",
        TraceAttributes::new(),
        Some(&step_end),
        Some(&ev),
    );

    let spans = drained(dir.path(), sweep_id);
    let run = spans
        .iter()
        .find(|s| s.name == SpanName::RuntimeRun)
        .unwrap();
    let attempt = spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap();
    assert_eq!(run.attributes.get(SESSION_ID).map(String::as_str), Some(CLAUDE_UUID));
    assert_eq!(run.attributes.get(SESSION_STORE).map(String::as_str), Some("claude-projects"));
    assert_eq!(attempt.attributes.get(SESSION_ID), run.attributes.get(SESSION_ID));
    assert_eq!(attempt.attributes.get(SESSION_STORE), run.attributes.get(SESSION_STORE));
}

#[test]
#[serial_test::serial]
fn only_the_launch_named_in_the_log_receives_the_session() {
    let dir = traced_root();
    // Exercise both close paths, including sibling runs with the same owner PID.
    for child_exit in [false, true] {
        let execution = if child_exit {
            "child-exit"
        } else {
            "step-close"
        };
        let store = TraceStore::new(dir.path());
        let root = store.load_or_create(dir.path(), execution).unwrap().context;
        let journal = Journal::for_context(&store.path(dir.path(), execution));
        journal
            .start(root.clone(), None, SpanName::Sweep, chrono::Utc::now(), Default::default())
            .unwrap();
        let open = |parent: &TraceContext, name, attrs| {
            journal
                .start(parent.child(), Some(parent), name, chrono::Utc::now(), attrs)
                .unwrap()
                .record
                .context
        };
        let attempt = open(&root, SpanName::RoleAttempt, Default::default());
        let run = open(&attempt, SpanName::RuntimeRun, attributes(&[("loom.runtime", "codex")]));
        for runtime in ["codex", "opencode"] {
            let sibling = open(&root, SpanName::RoleAttempt, Default::default());
            open(&sibling, SpanName::RuntimeRun, attributes(&[("loom.runtime", runtime)]));
        }
        open(&root, SpanName::RoleAttempt, Default::default());

        // Container launches start with owner 0. Exercise the shared-PID
        // case on every host, independently of how the test process started.
        for span in journal.active().unwrap() {
            journal
                .set_owner(&span.record.context, std::process::id())
                .unwrap();
        }
        let mut log = Vec::new();
        write_binding(&mut log, &run, Some(StoreHint::CodexStore("codex-profile:alpha".into())))
            .unwrap();
        let log = format!("{}session id: {CODEX_UUID}\n", String::from_utf8(log).unwrap());
        let evidence = LaunchSessionEvidence {
            runtime: Some("codex"),
            log_region: Some(&log),
            ..Default::default()
        };
        if child_exit {
            child_exited_with_evidence(dir.path(), execution, "success", None, Some(&evidence));
        }
        finish_execution_observing_with_evidence(
            dir.path(),
            execution,
            "success",
            Default::default(),
            None,
            (!child_exit).then_some(&evidence),
        );
        let spans = drained(dir.path(), execution);
        assert_eq!(spans.len(), 8);
        for span in spans {
            if child_exit && span.context == run {
                assert_eq!(span.attributes["loom.timing_source"], "child_exit_observed");
            }
            let expected = span.context == run || span.context == attempt;
            assert_eq!(
                span.attributes.get(SESSION_ID).map(String::as_str),
                expected.then_some(CODEX_UUID)
            );
            assert_eq!(
                span.attributes.get(SESSION_STORE).map(String::as_str),
                expected.then_some("codex-profile:alpha")
            );
        }
    }
}

#[test]
#[serial_test::serial]
fn step_evidence_requires_a_unique_matching_launch_even_for_a_childless_attempt() {
    let dir = traced_root();
    let store = TraceStore::new(dir.path());
    let execution = "step-attempt-binding";
    let root = store.load_or_create(dir.path(), execution).unwrap().context;
    let journal = Journal::for_context(&store.path(dir.path(), execution));
    let attempt = journal
        .start(
            root.child(),
            Some(&root),
            SpanName::RoleAttempt,
            chrono::Utc::now(),
            attributes(&[("loom.runtime", "codex")]),
        )
        .unwrap();
    let sibling = journal
        .start(
            root.child(),
            Some(&root),
            SpanName::RoleAttempt,
            chrono::Utc::now(),
            attributes(&[("loom.runtime", "opencode")]),
        )
        .unwrap();
    let active = journal.active().unwrap();
    let banner = format!("session id: {CODEX_UUID}\n");
    let bind_region = |region: &str| {
        bind(
            &LaunchSessionEvidence {
                runtime: Some("codex"),
                log_region: Some(region),
                ..Default::default()
            },
            &active,
            None,
        )
    };
    let header = format!("{SPAN_MARKER}{}\n", attempt.record.context.traceparent());
    let other = format!("{SPAN_MARKER}{}\n", sibling.record.context.traceparent());
    assert!(bind_region(&banner).is_none());
    assert!(bind_region(&format!("{header}{other}{banner}")).is_none());
    assert!(bind_region(&format!("{other}{banner}")).is_none());
    assert!(bind_region(&format!("{banner}{header}")).is_none());
    assert!(bind_region(&format!("{header}{CODEX_STORE_MARKER}unmapped\n{banner}")).is_none());
    let log = format!("{header}{banner}");
    let evidence = LaunchSessionEvidence {
        runtime: Some("codex"),
        log_region: Some(&log),
        ..Default::default()
    };
    finish_execution_observing_with_evidence(
        dir.path(),
        execution,
        "success",
        Default::default(),
        None,
        Some(&evidence),
    );
    let spans = drained(dir.path(), execution);
    assert_eq!(spans.len(), 2);
    for span in spans {
        assert_eq!(
            span.attributes.get(SESSION_ID).map(String::as_str),
            (span.context == attempt.record.context).then_some(CODEX_UUID)
        );
    }
}

#[test]
#[serial_test::serial]
fn explicit_codex_home_must_be_an_exact_archive_location() {
    let root = Path::new("/fixture/profiles");
    for account in [Some("alpha"), None] {
        for unknown in [
            "/fixture/external/alpha",
            "/fixture/profiles/alpha/alternate",
            "/other/codex-profiles/alpha",
        ] {
            assert_eq!(classify_codex_store(account, Some(Path::new(unknown)), Some(root)), None);
        }
        assert_eq!(
            classify_codex_store(account, Some(&root.join("alpha")), Some(root)).as_deref(),
            Some("codex-profile:alpha")
        );
    }
}

#[test]
fn dispatch_session_reader_ignores_invalid_bytes_outside_this_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("step.log");
    std::fs::write(&path, b"==== loom-daemon dispatch: sweep_id=older ====\n\xff\n==== loom-daemon dispatch: sweep_id=current ====\nsession event\n==== loom-daemon dispatch: sweep_id=later ====\n\xfe\n").unwrap();
    assert_eq!(
        crate::step_dispatch::outcome_ledger::read_dispatch_region(&path, "current").as_deref(),
        Some("session event\n")
    );
}

#[test]
fn opencode_launch_seat_is_read_from_the_launcher_marker() {
    let log = "spawn-worker: opencode seat=seat-beta (from LOOM_ACCOUNT_PROVIDER)\n\
               # LOOM_SEAT seat=seat-beta container=c containment=x\n";
    assert_eq!(parse_loom_seat(log).as_deref(), Some("seat-beta"));
    assert_eq!(parse_loom_seat("# LOOM_SEAT seat=../x\n"), None);
    assert_eq!(parse_loom_seat("no marker\n"), None);
}
