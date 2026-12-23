//! The launch argument, stored session identity, journal close and OTLP mapping
//! are all real. Only OpenCode's event producer and session table are fixtures.
use crate::observability::lifecycle;
use crate::observability::otlp::build_traces_request;
use crate::telemetry::trace::{journal::Journal, store::TraceStore, SpanName, TraceContext};
use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};
use crate::types::{SweepInfo, SweepKind};
use chrono::Utc;
use std::collections::BTreeMap;
use std::io::Write;
use std::process::Stdio;
use std::{path::Path, process::Command};

fn root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".loom")).unwrap();
    std::fs::write(dir.path().join(".loom/config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#).unwrap();
    dir
}

fn exported(root: &Path, execution: &str, run: &TraceContext) -> serde_json::Value {
    let mut envelopes = Vec::new();
    Journal::for_context(&TraceStore::new(root).path(root, execution))
        .drain(|record| {
            envelopes.push(TelemetryEnvelope::new("host", TelemetryRecord::Span(record)));
            Ok(())
        })
        .unwrap();
    let request = build_traces_request(&envelopes).unwrap();
    let json = serde_json::to_value(request).unwrap();
    let spans = json["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    spans
        .iter()
        .find(|span| {
            span["spanId"] == run.span_id.as_str()
                && span["traceId"] == run.trace_id.as_str()
                && span["name"] == "loom.runtime.run"
        })
        .unwrap()
        .clone()
}

fn assert_close(span: &serde_json::Value, result: &str, class: Option<&str>) {
    let attrs = span["attributes"].as_array().unwrap();
    let attr = |name: &str| {
        attrs
            .iter()
            .find(|kv| kv["key"] == name)
            .and_then(|kv| kv["value"]["stringValue"].as_str())
    };
    assert_eq!(attr("loom.failure_class"), class);
    assert_eq!(attr("loom.result"), Some(result));
    assert_eq!(attr("loom.timing_source"), Some("child_exit_observed"));
    assert_eq!(span["status"]["code"], if result == "success" { 1 } else { 2 });
    let msg = span["status"]["message"].as_str().unwrap_or("");
    if result == "success" {
        assert!(msg.is_empty(), "success span must have empty message: {msg}");
    } else {
        assert_eq!(msg, format!("runtime run ended with {result} ({})", class.unwrap_or("")));
    }
    assert!(!span.to_string().contains("PRIVATE_DIAGNOSTIC"));
}

#[test]
#[serial_test::serial]
fn opencode_runtime_failure_survives_completion_and_otlp() {
    let dir = root();
    let root = dir.path();
    let (mut registry, _) = crate::sweep_registry::test_support::fixture_registry(root);
    let log = root.join("role-judge.log");
    let db_path = root.join("fixture.db");
    let _pin = crate::tokens_pool::opencode_db_env::OpencodeDbEnv::set(&db_path);
    let db = rusqlite::Connection::open(db_path).unwrap();
    db.execute_batch("CREATE TABLE session (id TEXT PRIMARY KEY, title TEXT)")
        .unwrap();

    let cases = [
        ("locked", "failure", Some("sqlite-lock")),
        ("api", "failure", Some("provider-error")),
        ("deadline", "failure", Some("runtime-timeout")),
        ("unknown", "failure", Some(lifecycle::UNCLASSIFIED)),
        ("recovered", "failure", Some(lifecycle::UNCLASSIFIED)),
        ("tool", "failure", Some(lifecycle::UNCLASSIFIED)),
        ("limited", "failure", Some("rate-limited")),
        ("ok", "success", None),
    ];
    let mut runs: BTreeMap<_, _> = cases
        .iter()
        .map(|(session, result, _)| {
            let sweep =
                lifecycle::begin(root, session, SpanName::Sweep, Default::default()).unwrap();
            let run = sweep
                .child(
                    SpanName::RuntimeRun,
                    lifecycle::attributes(&[("loom.runtime", "opencode"), ("loom.role", "judge")]),
                )
                .unwrap();
            let mut cli = Command::new("opencode");
            cli.args(["run", "--format", "json"]);
            lifecycle::opencode::bind(&mut cli, run.context());
            let args: Vec<_> = cli.get_args().collect();
            assert_eq!(args[3], "--title");
            db.execute(
                "INSERT INTO session VALUES (?1, ?2)",
                [*session, args[4].to_str().unwrap()],
            )
            .unwrap();
            // Keep every child alive with its own stdin until the shared log
            // is complete, so all eight same-role runs overlap.
            let child = Command::new("sh")
                .args([
                    "-c",
                    "cat; exit \"$1\"",
                    "fixture",
                    if *result == "success" { "0" } else { "1" },
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            lifecycle::child_spawned(root, session, pid);
            Journal::for_context(&TraceStore::new(root).path(root, session))
                .set_owner(run.context(), pid)
                .unwrap();
            (*session, (run, child))
        })
        .collect();

    let events = r#"{"type":"error","sessionID":"recovered","error":{"name":"APIError","data":{"isRetryable":true,"statusCode":429}}}
{"type":"error","sessionID":"deadline","error":{"name":"TimeoutError","data":{"message":"PRIVATE_DIAGNOSTIC"}}}
{"type":"step_start","sessionID":"recovered"}
{"type":"error","sessionID":"locked","error":{"name":"TimeoutError","data":{"cause":{"name":"SQLiteError","message":"database is locked PRIVATE_DIAGNOSTIC"}}}}
{"type":"tool_result","sessionID":"tool","output":{"type":"error","error":{"name":"APIError","data":{"message":"PRIVATE_DIAGNOSTIC"}}}}
{"type":"text","sessionID":"recovered","part":{"text":"continued"}}
{"type":"error","sessionID":"limited","error":{"type":"provider.rate_limit","status":429}}
{"type":"error","sessionID":"api","error":{"name":"APIError","data":{"statusCode":503,"message":"PRIVATE_DIAGNOSTIC"}}}
{"type":"step_start","sessionID":"limited"}
{"type":"error","sessionID":"ok","error":{"name":"APIError"}}
 "#;
    // One writer appends the interleaved events while every child is alive.
    // Children appending concurrently tore a line from its newline, and the
    // reverse scan stops at the malformed line.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(format!("{}\n", events.trim()).as_bytes())
        .unwrap();
    for (_, child) in runs.values_mut() {
        drop(child.stdin.take());
        child.wait().unwrap();
    }
    for (session, result, class) in cases {
        let (run, child) = runs.remove(session).unwrap();
        let pid = child.id();
        let code = Some(i32::from(result != "success"));
        registry.entries.insert(
            session.into(),
            SweepInfo::test_fixture(session, SweepKind::Issue(16594), pid, log.clone()),
        );
        registry.children.insert(session.into(), child);
        assert_eq!(registry.poll_liveness(session, pid), (true, code));
        assert_close(&exported(root, session, run.context()), result, class);
    }
}

#[test]
#[serial_test::serial]
fn opencode_role_ceiling_closes_the_owned_runtime() {
    use crate::role_runner::RoleTickOutcome;
    let dir = root();
    let root = dir.path();
    let mut run_ctx = None;
    let (_, trace) = lifecycle::role_invocation(root, "judge", || {
        let mut cmd = Command::new("opencode");
        let execution = lifecycle::role_command(&mut cmd).unwrap();
        let ctx = TraceStore::load(&TraceStore::new(root).path(root, &execution))
            .unwrap()
            .context;
        let journal = Journal::for_context(&TraceStore::new(root).path(root, &execution));
        let run = journal
            .start(
                ctx.child(),
                Some(&ctx),
                SpanName::RuntimeRun,
                Utc::now(),
                lifecycle::attributes(&[("loom.runtime", "opencode")]),
            )
            .unwrap();
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        journal.set_owner(&run.record.context, pid).unwrap();
        run_ctx = Some(run.record.context);
        lifecycle::role_child_spawned(pid);
        let outcome = crate::role_runner::terminate_timed_out(
            &mut child,
            pid,
            Path::new("sleep"),
            &root.join("judge.log"),
            Some(0.0),
            |observed| {
                assert!(observed);
                lifecycle::role_child_exited("timeout");
            },
        );
        assert!(matches!(outcome, RoleTickOutcome::Failure(_)));
        outcome
    });
    assert_close(
        &exported(root, &trace.unwrap().execution, &run_ctx.unwrap()),
        "timeout",
        Some("timeout-ceiling"),
    );
}

/// #17686: a Claude or Codex step reaped through the same close names its
/// class from its own dispatch section and exit code, and quotes neither.
#[test]
#[serial_test::serial]
fn claude_and_codex_step_runs_close_with_their_exit_class() {
    let dir = root();
    let root = dir.path();
    let (mut registry, _) = crate::sweep_registry::test_support::fixture_registry(root);
    let terminal = "# LOOM_TERMINAL_RESULT v=2 provider=codex account=acct-1 \
                    category=TOKEN_EXPIRED exit_code=1 model=gpt-5";
    let started = "# LOOM_CLI_START runtime=x\nPRIVATE_DIAGNOSTIC";
    for (id, runtime, body, class) in [
        ("bare", "claude", Some(started.to_owned()), "exit-1"),
        (
            "transient",
            "claude",
            Some(format!("{started}\nExecution error")),
            "execution-error",
        ),
        ("adapter", "codex", Some(format!("{started}\n{terminal}")), "credential-expired"),
        (
            "early",
            "codex",
            Some("PRIVATE_DIAGNOSTIC".to_owned()),
            "preflight-no-cli-start",
        ),
        // No section to read: the exit code still says something.
        ("silent", "claude", None, "exit-1"),
    ] {
        let sweep = lifecycle::begin(root, id, SpanName::Sweep, Default::default()).unwrap();
        let run = sweep
            .child(
                SpanName::RuntimeRun,
                lifecycle::attributes(&[("loom.runtime", runtime), ("loom.role", "judge")]),
            )
            .unwrap();
        let child = Command::new("sh").args(["-c", "exit 1"]).spawn().unwrap();
        let pid = child.id();
        lifecycle::child_spawned(root, id, pid);
        Journal::for_context(&TraceStore::new(root).path(root, id))
            .set_owner(run.context(), pid)
            .unwrap();
        let log = root.join(format!("{id}.log"));
        if let Some(body) = body {
            // The next dispatch's own death is not this one's.
            std::fs::write(
                &log,
                format!(
                    "==== loom-daemon dispatch: t sweep_id={id} item=1 step=judge ====\n{body}\n\
                     ==== loom-daemon dispatch: t sweep_id=later item=1 step=judge ====\n\
                     # AUTH_PREFLIGHT_FAILED\n"
                ),
            )
            .unwrap();
        }
        let mut info = SweepInfo::test_fixture(id, SweepKind::Issue(17686), pid, log);
        info.runtime = runtime.into();
        registry.entries.insert(id.into(), info);
        registry.children.insert(id.into(), child);
        let ended = std::time::Instant::now();
        while !registry.poll_liveness(id, pid).0 {
            assert!(ended.elapsed().as_secs() < 30, "{id}: the child never exited");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_close(&exported(root, id, run.context()), "failure", Some(class));
    }
}
