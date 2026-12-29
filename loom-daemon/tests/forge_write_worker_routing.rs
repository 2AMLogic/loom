//! End-to-end: ordinary comments and proposal issues through a **stub**
//! `github-write` Worker (#17593). Each case runs the real binary — as the
//! agent `gh` front, or as `loom-daemon forge …` — from a temporary GitHub
//! checkout, against a loopback Worker and a recording `gh` stub
//! (`LOOM_GH_BIN`). The request log and the stub's call log together say
//! which route a write took, so a comment that reaches the wrong one cannot
//! pass. No live Worker and no GitHub.
//!
//! The decision itself (marker families, every answer class, key stability)
//! is pinned in `src/forge_write_worker_tests.rs`; this file pins the wiring.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const COMMENT_URL: &str = "https://github.com/o/r/issues/12#issuecomment-99";
const DIRECT_URL: &str = "https://github.com/o/r/issues/12#issuecomment-direct";
const KEY: &str = "stub-fleet-roles-key";

/// The direct path: logs its argv, answers the write-scope probe, and prints
/// what `gh` prints for a comment or a created issue.
const GH_STUB: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$STUB_LOG"
case "$1 $2" in
  'issue comment'|'pr comment')
    if [ "$4" = "--body-file" ]; then cat "$5" > "$STUB_LOG.body"; fi
    echo 'https://github.com/o/r/issues/12#issuecomment-direct' ;;
  'issue create') echo 'https://github.com/o/r/issues/77' ;;
  'api '*)
    case "$*" in
      *"--hostname github.com --paginate --jq "*) if [ -f "$STUB_LOG.existing" ]; then cat "$STUB_LOG.existing"; else echo '[]'; fi ;;
      *comments*) echo '{"html_url":"https://github.com/o/r/issues/12#issuecomment-direct","id":5}' ;;
      *permissions*) echo '{"admin":false,"maintain":false,"push":true,"triage":true,"pull":true}' ;;
      *) echo '{}' ;;
    esac ;;
esac
exit 0
"#;

/// A scripted Worker on a loopback socket: answers in order, records every
/// request, and answers `500` to anything past its script.
struct Worker {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

impl Worker {
    /// `script` is `(status line, extra header lines, JSON body)` per request.
    fn start(script: Vec<(&'static str, &'static str, Value)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let (requests, stop) = (Arc::clone(&requests), Arc::clone(&stop));
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(60);
                let mut script = script.into_iter();
                while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let Some(request) = read_request(&mut stream) else {
                                continue;
                            };
                            requests.lock().unwrap().push(request);
                            let (status, headers, body) = script.next().unwrap_or((
                                "500 Internal Server Error",
                                "",
                                json!({"error": "unscripted"}),
                            ));
                            if status == "drop response" {
                                continue;
                            }
                            let body = body.to_string();
                            let response = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                }
            })
        };
        Self {
            base,
            requests,
            stop,
            handle,
        }
    }

    /// A Worker that must not be asked: any request it gets is recorded.
    fn silent() -> Self {
        Self::start(Vec::new())
    }

    /// Stop and return each request as `(request line, headers, JSON body)`.
    fn finish(self) -> Vec<(String, String, Value)> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().unwrap();
        let raw = self.requests.lock().unwrap().clone();
        raw.iter()
            .map(|r| {
                let (head, body) = r.split_once("\r\n\r\n").unwrap();
                let (line, headers) = head.split_once("\r\n").unwrap_or((head, ""));
                (
                    line.to_string(),
                    headers.to_lowercase(),
                    serde_json::from_str(body).unwrap_or(Value::Null),
                )
            })
            .collect()
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> Option<String> {
    stream.set_nonblocking(false).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut raw = Vec::new();
    let mut buf = [0_u8; 8192];
    loop {
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if body.len() >= length {
                return Some(text);
            }
        }
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
    }
}

fn ok_comment() -> (&'static str, &'static str, Value) {
    (
        "200 OK",
        "",
        json!({"id": 99, "url": COMMENT_URL, "number": 12, "replayed": false}),
    )
}

struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        // `work/.loom` makes the checkout a Loom-installed one, which the
        // write-scope check asks of `forge comment` and `forge create-issue`.
        for d in ["bin", "work/.loom", "tmp", "home"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        let stub = root.path().join("next-gh");
        std::fs::write(&stub, GH_STUB).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_loom-daemon"),
            root.path().join("bin").join("gh"),
        )
        .unwrap();
        let sandbox = Self { root };
        let work = sandbox.p("work");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["remote", "add", "origin", "git@github.com:o/r.git"],
        ] {
            let done = Command::new("git")
                .args(args)
                .current_dir(&work)
                .env("HOME", sandbox.p("home"))
                .output()
                .unwrap();
            assert!(done.status.success(), "git {args:?}");
        }
        sandbox
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// Turn the route on the way a fleet does: in the workspace's config.
    fn enable_in_config(&self) {
        std::fs::create_dir_all(self.p("work/.loom")).unwrap();
        std::fs::write(
            self.p("work/.loom/config.json"),
            r#"{"forge":{"writeWorker":{"enabled":true}}}"#,
        )
        .unwrap();
    }

    fn command(&self, program: &Path, args: &[&str], worker: &Worker) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(self.p("work"))
            .env("LOOM_GH_BIN", self.p("next-gh"))
            .env("STUB_LOG", self.p("calls.log"))
            .env("TMPDIR", self.p("tmp"))
            .env("HOME", self.p("home"))
            .env("LOOM_LISTING_CACHE_DIR", self.p("tmp/etag-cache"))
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", self.p("tmp/write-scope"))
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_CONFIG_DEFAULTS_FILE", self.p("tmp/no-defaults.json"))
            .env("GITHUB_WRITE_BROKER_URL", &worker.base)
            .env("FLEET_ROLES_GITHUB_WRITE_KEY", KEY)
            .env("LOOM_SWEEP_ID", "sweep-test-1")
            .stdin(Stdio::null());
        for k in [
            "LOOM_FORGE_WRITE_WORKER",
            "FLEET_ROLES_GITHUB_WRITE_KEY_FILE",
            "LOOM_GH_NO_CACHE",
            "GH_CACHE_DISABLE",
            "LOOM_GH_FRONT_ACTIVE",
            "LOOM_GH_GATEWAY_DIR",
            "LOOM_GH_READER_ROOT",
            "LOOM_REPO",
            "GH_REPO",
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GH_HOST",
            "LOOM_FORGE_CALL_STATS_DIR",
            "LOOM_GH_BOOKED",
            "LOOM_GH_GUARD",
            "LOOM_GH_SANCTIONED_SCRIPT",
            "LOOM_GH_UNSAFE",
            "LOOM_ROLE",
            "GH_CONFIG_DIR",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "LOOM_PICK_JOURNAL",
            "LOOM_TRACEPARENT",
            "LOOM_DASHBOARD_URL",
        ] {
            cmd.env_remove(k);
        }
        cmd
    }

    /// Run the agent `gh` front.
    fn gh(&self, args: &[&str], worker: &Worker) -> Output {
        self.command(&self.p("bin/gh"), args, worker)
            .output()
            .unwrap()
    }

    /// Run `loom-daemon <args>`.
    fn daemon(&self, args: &[&str], worker: &Worker) -> Output {
        self.command(Path::new(env!("CARGO_BIN_EXE_loom-daemon")), args, worker)
            .output()
            .unwrap()
    }

    /// What the direct path was asked to do.
    fn direct_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.p("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The direct path's content-creating writes.
    fn direct_writes(&self) -> Vec<String> {
        self.direct_calls()
            .into_iter()
            .filter(|c| {
                c.starts_with("issue comment")
                    || c.starts_with("pr comment")
                    || c.starts_with("issue create")
                    || (c.starts_with("api") && (c.contains("POST") || c.contains("--input")))
            })
            .collect()
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

// ---------------------------------------------------------------------------
// The agent `gh` front.
// ---------------------------------------------------------------------------

#[test]
fn with_the_route_off_a_comment_is_the_direct_call_it_always_was() {
    let sandbox = Sandbox::new();
    let worker = Worker::silent();
    let o = sandbox.gh(&["issue", "comment", "12", "--body", "Looks right to me."], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), DIRECT_URL);
    assert_eq!(sandbox.direct_calls(), vec!["issue comment 12 --body Looks right to me."]);
    assert!(worker.finish().is_empty(), "no request without the setting");
    assert!(!err(&o).contains("github-write"), "{}", err(&o));
}

#[test]
fn with_the_route_on_an_ordinary_issue_comment_goes_to_the_worker() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![ok_comment()]);
    let o = sandbox.gh(&["issue", "comment", "12", "--body", "Looks right to me."], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), COMMENT_URL, "stdout is the comment URL, as gh prints it");
    assert!(sandbox.direct_writes().is_empty(), "{:?}", sandbox.direct_calls());
    let requests = worker.finish();
    assert_eq!(requests.len(), 1);
    let (line, headers, body) = &requests[0];
    assert_eq!(line, "POST /v1/comment HTTP/1.1");
    assert!(headers.contains(&format!("authorization: bearer {KEY}")));
    assert_eq!(body["repo"], "o/r");
    assert_eq!(body["number"], 12);
    assert_eq!(body["body"], "Looks right to me.");
    assert_eq!(body["idempotency_key"].as_str().unwrap().len(), 64);
}

#[test]
fn a_pr_comment_from_a_body_file_goes_to_comment_pr() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    std::fs::write(sandbox.p("tmp/body.md"), "Rebased onto main.\n").unwrap();
    let worker = Worker::start(vec![ok_comment()]);
    let file = sandbox.p("tmp/body.md");
    let o = sandbox.gh(
        &[
            "pr",
            "comment",
            "12",
            "-R",
            "o/r",
            "--body-file",
            file.to_str().unwrap(),
        ],
        &worker,
    );
    assert!(o.status.success(), "{}", err(&o));
    let requests = worker.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "POST /v1/comment_pr HTTP/1.1");
    assert_eq!(requests[0].2["body"], "Rebased onto main.\n");
    assert!(sandbox.direct_writes().is_empty());
}

#[test]
fn a_comment_with_a_control_marker_goes_direct_and_the_worker_never_hears_of_it() {
    for body in [
        "<!-- loom:lease host=host-1 sweep=sweep-1 -->\nThis issue is being worked.",
        "Approved.\n\n<!-- loom:verdict-sha sha=abc verdict=approved -->",
        "<!-- loom:park owner=curator -->\nWaiting on #3.",
        "<!-- loom:operator-decision:start -->\n```decision\n{}\n```\n<!-- loom:operator-decision:end -->",
        "Champion Review: APPROVED",
        "Clear the hold.",
        "@reviewer Please, override: CI has passed.",
        "proceed with merge",
        "Merge it anyway!",
    ] {
        let sandbox = Sandbox::new();
        sandbox.enable_in_config();
        let worker = Worker::silent();
        let o = sandbox.gh(&["issue", "comment", "12", "--body", body], &worker);
        assert!(o.status.success(), "{body:?}: {}", err(&o));
        assert_eq!(out(&o), DIRECT_URL, "{body:?}");
        assert_eq!(sandbox.direct_writes().len(), 1, "{body:?}");
        assert!(worker.finish().is_empty(), "{body:?} reached the Worker");
    }
}

#[test]
fn a_throttle_is_reported_retryable_and_never_sent_direct() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![(
        "429 Too Many Requests",
        "Retry-After: 600\r\n",
        json!({"error": "rate_limited", "detail": "the App is paced", "status": 429}),
    )]);
    let o = sandbox.gh(&["issue", "comment", "12", "--body", "Looks right to me."], &worker);
    assert_eq!(o.status.code(), Some(75), "{}", err(&o));
    assert_eq!(out(&o), "");
    let stderr = err(&o);
    assert!(stderr.contains("not sent direct"), "{stderr}");
    assert!(stderr.contains("in about 600s"), "{stderr}");
    assert!(sandbox.direct_writes().is_empty(), "{:?}", sandbox.direct_calls());
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_short_throttle_is_waited_on_and_the_retry_carries_the_same_key() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![
        (
            "429 Too Many Requests",
            "Retry-After: 1\r\n",
            json!({"error": "rate_limited", "status": 429}),
        ),
        ok_comment(),
    ]);
    let started = Instant::now();
    let o = sandbox.gh(&["issue", "comment", "12", "--body", "Looks right to me."], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert!(started.elapsed() >= Duration::from_secs(1), "it waited for Retry-After");
    assert_eq!(out(&o), COMMENT_URL);
    let requests = worker.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].2, requests[1].2, "the retry is the same request");
    assert!(sandbox.direct_writes().is_empty());
}

#[test]
fn a_replacement_sweep_after_a_pre_write_throttle_keeps_the_content_key() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let args = ["issue", "comment", "12", "--body", "Looks right to me."];
    let lost = Worker::start(vec![(
        "429 Too Many Requests",
        "Retry-After: 900\r\n",
        json!({"error": "rate_limited", "status": 429}),
    )]);
    assert_eq!(sandbox.gh(&args, &lost).status.code(), Some(75));
    let first = lost.finish();
    let again = Worker::start(vec![ok_comment()]);
    let replacement = sandbox
        .command(&sandbox.p("bin/gh"), &args, &again)
        .env("LOOM_SWEEP_ID", "replacement-sweep")
        .env("FLEET_ROLES_GITHUB_WRITE_KEY", "different-fake-caller")
        .output()
        .unwrap();
    assert!(replacement.status.success(), "{}", err(&replacement));
    let second = again.finish();
    assert_eq!(first[0].2["idempotency_key"], second[0].2["idempotency_key"]);
}

#[test]
fn a_lost_response_then_a_refusal_requires_reconciliation_before_handoff() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    for (status, error) in [
        ("403 Forbidden", "label_refused"),
        ("429 Too Many Requests", "writer_held"),
    ] {
        let worker = Worker::start(vec![
            ("drop response", "", Value::Null),
            (status, "Retry-After: 900\r\n", json!({"error":error})),
        ]);
        let o = sandbox.daemon(
            &[
                "forge",
                "create-issue",
                "--title",
                "T",
                "--body",
                "B",
                "--label",
                "loom:important",
                "--json",
            ],
            &worker,
        );
        assert_eq!(o.status.code(), Some(1), "an unresolved write cannot be deferred");
        let result: Value = serde_json::from_str(&out(&o)).unwrap();
        assert_eq!(result["error"], "may_exist");
        assert_eq!(result["may_exist"], true);
        let seen = worker.finish();
        assert_eq!(seen.len(), 2);
        let key = seen[0].2["idempotency_key"].as_str().unwrap();
        assert_eq!(seen[1].2["idempotency_key"], key);
        assert!(result["message"].as_str().unwrap().contains(key));
        assert!(sandbox.direct_writes().is_empty());
    }
}

#[test]
fn a_replacement_caller_recovers_the_first_callers_comment_from_github() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let args = ["issue", "comment", "12", "--body", "An ordinary update."];
    let lost = Worker::start(vec![
        ("drop response", "", Value::Null),
        ("403 Forbidden", "", json!({"error":"op_not_allowed"})),
    ]);
    let first = sandbox.gh(&args, &lost);
    assert_eq!(first.status.code(), Some(1));
    let seen = lost.finish();
    let key = seen[0].2["idempotency_key"].as_str().unwrap();
    assert!(err(&first).contains(key));
    let receipt = json!({"user":{"type":"Bot","login":"2am-bot-issues-o[bot]"},
        "html_url":COMMENT_URL, "body":format!("An ordinary update.\n\n<!-- 2am-bot-issues fleet-roles-host-a comment {key} -->\n— filed by fleet-roles-host-a via 2am-bot-issues")});
    std::fs::write(sandbox.p("calls.log.existing"), json!([receipt]).to_string()).unwrap();
    let new_host = Worker::silent();
    let second = sandbox
        .command(&sandbox.p("bin/gh"), &args, &new_host)
        .env("LOOM_SWEEP_ID", "replacement")
        .env("FLEET_ROLES_GITHUB_WRITE_KEY", "fake-other-caller")
        .output()
        .unwrap();
    assert!(second.status.success(), "{}", err(&second));
    assert_eq!(out(&second), COMMENT_URL);
    assert!(new_host.finish().is_empty());
    assert!(sandbox.direct_writes().is_empty());
}

#[test]
fn a_filing_is_recovered_only_from_the_worker_apps_matching_receipt() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let args = [
        "forge",
        "create-issue",
        "--title",
        "T",
        "--body",
        "B",
        "--label",
        "loom:important",
        "--json",
    ];
    let worker = Worker::start(vec![(
        "429 Too Many Requests",
        "",
        json!({"error":"writer_held","retry_after":900}),
    )]);
    assert_eq!(sandbox.daemon(&args, &worker).status.code(), Some(75));
    let sent = worker.finish();
    let key = sent[0].2["idempotency_key"].as_str().unwrap();
    let body = format!("B\n\n<!-- 2am-bot-issues fleet-roles-host-a create_issue {key} -->\n— filed by fleet-roles-host-a via 2am-bot-issues");
    let forged = json!({"user":{"type":"User","login":"2am-bot-issues-o"},
        "title":"T", "number":123, "html_url":"https://github.com/o/r/issues/123","body":body});
    let real = json!({"user":{"type":"Bot","login":"2am-bot-issues-o[bot]"},
        "title":"T", "number":45, "html_url":"https://github.com/o/r/issues/45","body":body});
    std::fs::write(
        sandbox.p("calls.log.existing"),
        format!("{}\n{}", json!([forged]), json!([real])),
    )
    .unwrap();
    let quiet = Worker::silent();
    let replay = sandbox.daemon(&args, &quiet);
    assert!(replay.status.success(), "{}", err(&replay));
    let recovered: Value = serde_json::from_str(&out(&replay)).unwrap();
    assert_eq!(recovered["number"], 45);
    std::fs::write(sandbox.p("calls.log.existing"), "incomplete listing").unwrap();
    let unknown = sandbox.daemon(&args, &quiet);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(serde_json::from_str::<Value>(&out(&unknown)).unwrap()["may_exist"] == true);
    assert!(quiet.finish().is_empty());
    assert!(sandbox.direct_writes().is_empty());
}

#[test]
fn one_shot_body_file_reaches_gh_intact() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::silent();
    let mut child = sandbox
        .command(
            &sandbox.p("bin/gh"),
            &["issue", "comment", "12", "--body-file", "/dev/stdin"],
            &worker,
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let body = b"body from a pipe\n";
    child.stdin.take().unwrap().write_all(body).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{}", err(&result));
    assert_eq!(std::fs::read(sandbox.p("calls.log.body")).unwrap(), body);
    assert_eq!(sandbox.direct_writes().len(), 1);
    assert!(worker.finish().is_empty());
}

#[test]
fn only_a_verified_github_com_target_can_reach_the_worker() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::silent();
    let front = sandbox.p("bin/gh");
    let daemon = Path::new(env!("CARGO_BIN_EXE_loom-daemon"));
    let front_args = ["issue", "comment", "12", "--body", "private body"];
    let comment_args = ["forge", "comment", "12", "--body", "private body"];
    let issue_args = [
        "forge",
        "create-issue",
        "--title",
        "T",
        "--body",
        "private body",
        "--label",
        "loom:important",
    ];
    let entries = [
        (front.as_path(), front_args.as_slice()),
        (daemon, comment_args.as_slice()),
        (daemon, issue_args.as_slice()),
    ];
    for (program, args) in entries {
        for (key, value) in [
            ("GH_HOST", "enterprise.test"),
            ("GH_REPO", "enterprise.test/o/r"),
        ] {
            let o = sandbox
                .command(program, args, &worker)
                .env(key, value)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", err(&o));
        }
        let mut qualified = args.to_vec();
        qualified.extend(["--repo", "enterprise.test/o/r"]);
        let o = sandbox
            .command(program, &qualified, &worker)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", err(&o));
    }
    // Same owner/name and an explicit repository, but the checkout is Enterprise.
    let changed = Command::new("git")
        .current_dir(sandbox.p("work"))
        .args([
            "remote",
            "set-url",
            "origin",
            "https://enterprise.test/o/r.git",
        ])
        .status()
        .unwrap();
    assert!(changed.success());
    for (program, args) in entries {
        let mut explicit = args.to_vec();
        explicit.extend(["--repo", "o/r"]);
        let o = sandbox
            .command(program, &explicit, &worker)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", err(&o));
    }
    assert!(worker.finish().is_empty());
}

#[test]
fn a_stage_label_admitted_by_worker_policy_still_requires_proposal_authorship() {
    let sandbox = Sandbox::new();
    std::fs::write(
        sandbox.p("work/.loom/config.json"),
        r#"{"forge":{"writeWorker":{"enabled":true,"createLabels":["loom:hermit"]}}}"#,
    )
    .unwrap();
    let worker = Worker::silent();
    let o = sandbox.daemon(
        &[
            "forge",
            "create-issue",
            "--title",
            "Proposal",
            "--body",
            "B",
            "--label",
            "loom:hermit",
        ],
        &worker,
    );
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("trusted proposal author"));
    assert_eq!(sandbox.direct_writes().len(), 1);
    for role in ["architect", "hermit", "auditor"] {
        let o = sandbox
            .command(
                Path::new(env!("CARGO_BIN_EXE_loom-daemon")),
                &[
                    "forge",
                    "create-issue",
                    "--title",
                    "Proposal",
                    "--body",
                    "B",
                    "--label",
                    "loom:important",
                ],
                &worker,
            )
            .env("LOOM_ROLE", role)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", err(&o));
        assert!(err(&o).contains("trusted proposal author"));
    }
    assert!(worker.finish().is_empty());
}

#[test]
fn a_policy_refusal_makes_the_same_comment_direct_and_says_why() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![(
        "403 Forbidden",
        "",
        json!({"error": "repo_not_allowed", "detail": "o/r is not in the broker allowlist", "status": 403}),
    )]);
    let o = sandbox.gh(&["issue", "comment", "12", "--body", "Looks right to me."], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), DIRECT_URL);
    assert_eq!(sandbox.direct_writes(), vec!["issue comment 12 --body Looks right to me."]);
    let stderr = err(&o);
    assert!(
        stderr.contains("writing direct") && stderr.contains("repo_not_allowed"),
        "{stderr}"
    );
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_comment_aimed_at_a_repository_this_checkout_does_not_manage_is_never_routed() {
    // The Worker's key reaches every repository its policy admits; the route
    // must not carry a role's write anywhere write_scope would not (#9548).
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::silent();
    let o = sandbox.gh(
        &[
            "issue",
            "comment",
            "12",
            "--repo",
            "someone/else",
            "--body",
            "Looks right to me.",
        ],
        &worker,
    );
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        sandbox.direct_writes(),
        vec!["issue comment 12 --repo someone/else --body Looks right to me."],
        "gh keeps its own answer for it"
    );
    assert!(err(&o).contains("write scope"), "{}", err(&o));
    assert!(worker.finish().is_empty(), "nothing is asked of the Worker");
}

#[test]
fn with_the_route_on_and_no_caller_key_a_comment_stays_direct() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::silent();
    let o = sandbox
        .command(
            &sandbox.p("bin/gh"),
            &["issue", "comment", "12", "--body", "Looks right to me."],
            &worker,
        )
        .env_remove("FLEET_ROLES_GITHUB_WRITE_KEY")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), DIRECT_URL);
    assert!(err(&o).contains("no fleet-roles caller key"), "{}", err(&o));
    assert!(worker.finish().is_empty());
}

#[test]
fn the_environment_switch_turns_the_route_off_over_the_config() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::silent();
    let o = sandbox
        .command(
            &sandbox.p("bin/gh"),
            &["issue", "comment", "12", "--body", "Looks right to me."],
            &worker,
        )
        .env("LOOM_FORGE_WRITE_WORKER", "0")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), DIRECT_URL);
    assert!(worker.finish().is_empty());
}

#[test]
fn reviews_pr_creation_and_edits_are_never_offered_to_the_worker() {
    // #18048: bare `pr create` and `issue create` inside a sweep (`LOOM_SWEEP_ID`
    // is set by `Sandbox::command`) are blocked by the front before reaching
    // either the Worker or `gh`; called from `.loom/scripts/create-{pr,issue}.sh`
    // (`LOOM_GH_SANCTIONED_SCRIPT=1`), they reach `gh` directly without touching
    // the Worker.
    for blocked in [
        &["pr", "create", "--title", "T", "--body", "B"][..],
        &["issue", "create", "--title", "T", "--body", "B"],
    ] {
        let sandbox = Sandbox::new();
        sandbox.enable_in_config();
        let worker = Worker::silent();
        let o = sandbox.gh(blocked, &worker);
        assert_eq!(o.status.code(), Some(1), "{blocked:?}: {}", err(&o));
        assert!(err(&o).contains("BLOCKED:"), "{blocked:?}: {}", err(&o));
        assert!(sandbox.direct_calls().is_empty(), "{blocked:?}");
        assert!(worker.finish().is_empty(), "{blocked:?} reached the Worker");
    }

    for (args, sanctioned) in [
        (&["pr", "create", "--title", "T", "--body", "B"][..], true),
        (&["pr", "review", "12", "--approve", "--body", "LGTM"], false),
        (
            &[
                "issue",
                "comment",
                "12",
                "--edit-last",
                "--body",
                "fixed typo",
            ],
            false,
        ),
        (&["issue", "edit", "12", "--body", "new body"], false),
        (&["issue", "create", "--title", "T", "--body", "B"], true),
    ] {
        let sandbox = Sandbox::new();
        sandbox.enable_in_config();
        let worker = Worker::silent();
        let mut cmd = sandbox.command(&sandbox.p("bin/gh"), args, &worker);
        if sanctioned {
            cmd.env("LOOM_GH_SANCTIONED_SCRIPT", "1");
        }
        let o = cmd.output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", err(&o));
        assert_eq!(sandbox.direct_calls(), vec![args.join(" ")], "{args:?}");
        assert!(worker.finish().is_empty(), "{args:?} reached the Worker");
    }
}

// ---------------------------------------------------------------------------
// `loom-daemon forge comment` and `forge create-issue`.
// ---------------------------------------------------------------------------

#[test]
fn forge_comment_routes_prose_with_its_dashboard_link_and_keeps_markers_direct() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![ok_comment()]);
    let o = sandbox.daemon(&["forge", "comment", "12", "--body", "Curated; ready."], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), COMMENT_URL);
    assert!(sandbox.direct_writes().is_empty(), "{:?}", sandbox.direct_calls());
    let requests = worker.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "POST /v1/comment HTTP/1.1");
    let body = requests[0].2["body"].as_str().unwrap();
    assert!(body.starts_with("Curated; ready.\n\n[loom dashboard]("), "{body}");
    assert!(body.contains("/github.com/o/r/issues/12)"), "{body}");

    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::silent();
    let marker = "<!-- loom:lease host=host-1 sweep=sweep-1 -->\nlease";
    let o = sandbox.daemon(&["forge", "comment", "12", "--pr", "--body", marker], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), DIRECT_URL);
    assert_eq!(sandbox.direct_writes().len(), 1, "{:?}", sandbox.direct_calls());
    assert!(worker.finish().is_empty(), "a lease reached the Worker");
}

#[test]
fn forge_comment_exits_75_on_a_throttle_and_posts_nothing_direct() {
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![(
        "429 Too Many Requests",
        "",
        json!({"error": "quota_exceeded", "detail": "daily comments cap (2000) reached", "status": 429, "reset_at": "2026-12-22T00:00:00.000Z"}),
    )]);
    let o = sandbox.daemon(&["forge", "comment", "12", "--pr", "--body", "Rebased."], &worker);
    assert_eq!(o.status.code(), Some(75), "{}", err(&o));
    assert!(err(&o).contains("2026-12-22T00:00:00.000Z"), "{}", err(&o));
    assert!(sandbox.direct_writes().is_empty(), "{:?}", sandbox.direct_calls());
    let requests = worker.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "POST /v1/comment_pr HTTP/1.1");
}

#[test]
fn forge_create_issue_files_through_the_worker_only_what_its_policy_carries() {
    // The default filing carries `loom:triage`, which the Worker does not
    // set for a basic caller: direct, and the Worker is not asked.
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::silent();
    let o = sandbox.daemon(&["forge", "create-issue", "--title", "T", "--body", "B"], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), "https://github.com/o/r/issues/77");
    assert!(err(&o).contains("loom:triage"), "{}", err(&o));
    assert!(worker.finish().is_empty());

    // A filing whose only `loom:` label is on the Worker's create list.
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![(
        "200 OK",
        "",
        json!({"number": 41, "url": "https://github.com/o/r/issues/41", "dropped_labels": [], "replayed": false}),
    )]);
    let o = sandbox.daemon(
        &[
            "forge",
            "create-issue",
            "--title",
            "T",
            "--body",
            "B",
            "--label",
            "loom:important",
            "--json",
        ],
        &worker,
    );
    assert!(o.status.success(), "{}", err(&o));
    let printed: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(printed, json!({"number": 41, "url": "https://github.com/o/r/issues/41"}));
    assert!(sandbox.direct_writes().is_empty(), "{:?}", sandbox.direct_calls());
    let requests = worker.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "POST /v1/create_issue HTTP/1.1");
    assert_eq!(requests[0].2["title"], "T");
    assert_eq!(requests[0].2["labels"], json!(["loom:important"]));

    // The same filing, paced: deferred (75), never filed direct.
    let sandbox = Sandbox::new();
    sandbox.enable_in_config();
    let worker = Worker::start(vec![(
        "429 Too Many Requests",
        "Retry-After: 300\r\n",
        json!({"error": "rate_limited", "status": 429}),
    )]);
    let o = sandbox.daemon(
        &[
            "forge",
            "create-issue",
            "--title",
            "T",
            "--body",
            "B",
            "--label",
            "loom:important",
            "--json",
        ],
        &worker,
    );
    assert_eq!(o.status.code(), Some(75), "{}", err(&o));
    let printed: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(printed["error"], "deferred");
    assert_eq!(printed["retry_after_s"], 300);
    assert_eq!(printed["may_exist"], false);
    assert!(sandbox.direct_writes().is_empty(), "{:?}", sandbox.direct_calls());
    worker.finish();
}

#[test]
fn with_the_route_off_forge_create_issue_and_forge_comment_are_unchanged() {
    let sandbox = Sandbox::new();
    let worker = Worker::silent();
    let o = sandbox.daemon(
        &[
            "forge",
            "create-issue",
            "--title",
            "T",
            "--body",
            "B",
            "--label",
            "loom:important",
        ],
        &worker,
    );
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), "https://github.com/o/r/issues/77");
    let o = sandbox.daemon(&["forge", "comment", "12", "--body", "Curated; ready."], &worker);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), DIRECT_URL);
    assert!(!err(&o).contains("github-write"), "{}", err(&o));
    assert!(worker.finish().is_empty());
}
