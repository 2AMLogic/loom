//! End-to-end: the Rust guard in shadow (epic #17177) — this build's
//! `loom-daemon guard bash`, on its own and driven by the real
//! `defaults/hooks/guard-destructive-generic.sh`. Pins what the unit tests in
//! `guard_shadow/tests.rs` cannot: the subcommand is dispatched before the
//! runtime, enforcement signals a decision with its exit code, and
//! `--shadow` prints nothing. Both modes exercise the real journal without
//! storing commands and stop at their deadlines.
//!
//! On a loaded runner the watchdog can end a child before it produces the
//! expected decision or record (#17904). Retry a missing result only when
//! enough time has passed for the watchdog to fire. Check each child's exit,
//! output and span count before retrying, and report those diagnostics if an
//! expectation fails.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::fmt;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use loom_daemon::guard_shadow::{DECIDED_EXIT, MAX_DEADLINE_MS};
use loom_daemon::guard_verdict::command_sha;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");
const HOOK: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks/guard-destructive-generic.sh");
const TRACEPARENT: &str = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";
/// Limit on attempts for a result the watchdog may have interrupted.
const ATTEMPTS: usize = 5;
/// Default for this fixture, at the production cap.
const DEADLINE: Duration = Duration::from_millis(MAX_DEADLINE_MS);

/// One child's output and elapsed wall time, measured from before spawn.
struct Run {
    out: Output,
    elapsed: Duration,
}

impl fmt::Display for Run {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "exited {} after {:.3?}, stdout {:?}, stderr {:?}",
            self.out.status,
            self.elapsed,
            String::from_utf8_lossy(&self.out.stdout),
            String::from_utf8_lossy(&self.out.stderr)
        )
    }
}

impl Run {
    /// A shadow run or a watchdog exit has status 0 and prints nothing.
    fn assert_silent(&self) {
        assert_eq!(self.out.status.code(), Some(0), "{self}");
        assert!(self.out.stderr.is_empty(), "{self}");
        assert!(self.out.stdout.is_empty(), "{self}");
    }

    /// Check an enforcing result. An allow has no JSON but still exits
    /// `DECIDED_EXIT`. A silent status 0 is eligible for the deadline check.
    fn decided(&self, expected: Option<&str>) -> bool {
        if self.out.status.code() == Some(0) {
            self.assert_silent();
            return false;
        }
        assert_eq!(self.out.status.code(), Some(DECIDED_EXIT), "{self}");
        assert!(self.out.stderr.is_empty(), "{self}");
        if let Some(expected) = expected {
            let v: Value = serde_json::from_slice(&self.out.stdout)
                .unwrap_or_else(|e| panic!("invalid guard decision JSON ({e}): {self}"));
            assert_eq!(
                v["hookSpecificOutput"]["permissionDecision"], expected,
                "guard run: {self}"
            );
        } else {
            assert!(self.out.stdout.is_empty(), "expected a silent allow: {self}");
        }
        true
    }
}

struct Running {
    child: Child,
    start: Instant,
}

impl Running {
    fn spawn(mut cmd: Command, stdin: &str) -> Self {
        let start = Instant::now();
        let mut child = cmd.spawn().unwrap();
        give(child.stdin.take().unwrap(), stdin.as_bytes());
        Self { child, start }
    }

    fn output(self) -> Run {
        let out = self.child.wait_with_output().unwrap();
        Run {
            out,
            elapsed: self.start.elapsed(),
        }
    }

    fn exit_within(mut self, bound: Duration) -> Run {
        while self.child.try_wait().unwrap().is_none() {
            if self.start.elapsed() > bound {
                let _ = self.child.kill();
                let out = self.output();
                panic!("child still running after {bound:?}: {out}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.output()
    }
}

/// Write `bytes` to a child that may be gone already: the deadline can end it
/// between the spawn, or its opening the FIFO, and this write. A broken pipe
/// is then left to whatever judges the child's exit and journal.
fn give(mut to: impl Write, bytes: &[u8]) {
    match to.write_all(bytes) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => panic!("cannot write to the child: {e}"),
        _ => {}
    }
}

/// A spawn-to-exit observation includes any delay in the parent, so it only
/// rules out a watchdog exit when the observation is shorter than the deadline.
fn retry_on_deadline<T>(
    what: &str,
    deadline: Duration,
    mut step: impl FnMut() -> Result<T, Run>,
) -> T {
    let mut ended = Vec::new();
    for _ in 0..ATTEMPTS {
        match step() {
            Ok(left) => return left,
            Err(run) => {
                assert!(
                    run.elapsed >= deadline,
                    "missing {what} before the {deadline:?} watchdog could fire: {run}"
                );
                ended.push(run.to_string());
            }
        }
    }
    panic!("no {what} from {ATTEMPTS} children:\n{}", ended.join("\n"));
}

#[test]
#[should_panic(expected = "missing decision before the 500ms watchdog could fire")]
fn a_fast_missing_result_fails_on_the_first_attempt() {
    use std::os::unix::process::ExitStatusExt;

    let mut attempts = 0;
    retry_on_deadline("decision", DEADLINE, || {
        attempts += 1;
        assert_eq!(attempts, 1);
        let run = Run {
            out: Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            elapsed: Duration::from_millis(20),
        };
        run.decided(Some("deny")).then_some(()).ok_or(run)
    });
}

#[test]
#[should_panic(expected = "invalid guard decision JSON")]
fn a_decided_deny_without_json_fails_even_after_the_deadline() {
    use std::os::unix::process::ExitStatusExt;

    retry_on_deadline("decision", DEADLINE, || {
        let run = Run {
            out: Output {
                status: std::process::ExitStatus::from_raw(DECIDED_EXIT << 8),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            elapsed: DEADLINE,
        };
        run.decided(Some("deny")).then_some(()).ok_or(run)
    });
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&repo)
            .status()
            .unwrap()
            .success());
        Self { root }
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    fn context_file(&self) -> PathBuf {
        self.root.path().join("trace/context.json")
    }

    fn journal(&self) -> PathBuf {
        self.root.path().join("trace/context.jsonl")
    }

    fn input(&self, command: &str) -> String {
        json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": self.repo()})
            .to_string()
    }

    fn base(&self, program: &str, traced: bool) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("HOME", self.root.path())
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_GUARD_DECISION_LOG", "0")
            .env("LOOM_ROLE", "builder")
            // A debug build on a loaded machine can pass the 50 ms default
            // before it records; the deadline test sets its own.
            .env("LOOM_GUARD_SHADOW_DEADLINE_MS", DEADLINE.as_millis().to_string())
            .env("LOOM_RUNTIME", "claude")
            .env("LOOM_SWEEP_ID", "step-builder-17177-1")
            .env_remove("LOOM_TRACEPARENT")
            .env_remove("LOOM_TRACE_CONTEXT_FILE")
            .env_remove("LOOM_GUARD_RUST_SHADOW")
            .env_remove("LOOM_GUARD_RUST_SHADOW_SAMPLE")
            .env_remove("LOOM_FORCE_SCOPE")
            .env_remove("LOOM_WORKTREE_PATH")
            .env_remove("LOOM_WORKSPACE")
            .env_remove("LOOM_REPO")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if traced {
            cmd.env("LOOM_TRACE_CONTEXT_FILE", self.context_file())
                .env("LOOM_TRACEPARENT", TRACEPARENT);
        }
        cmd
    }

    fn feed(cmd: Command, stdin: &str) -> Output {
        Running::spawn(cmd, stdin).output().out
    }

    /// `loom-daemon guard bash <args>` on `command`.
    fn guard(&self, command: &str, traced: bool, args: &[&str]) -> Output {
        self.run(command, traced, args, &[]).out
    }

    /// [`Fixture::guard`] with more environment for the daemon.
    fn guard_with(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) -> Output {
        self.run(command, true, args, extra).out
    }

    fn run(&self, command: &str, traced: bool, args: &[&str], extra: &[(&str, &str)]) -> Run {
        let mut cmd = self.base(BIN, traced);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.args(["guard", "bash"]).args(args);
        Running::spawn(cmd, &self.input(command)).output()
    }

    fn deciding(&self, command: &str, traced: bool, expected: Option<&str>) {
        retry_on_deadline("decision", DEADLINE, || {
            let run = self.run(command, traced, &[], &[]);
            run.decided(expected).then_some(()).ok_or(run)
        });
    }

    fn enforcing_recording(&self, command: &str, expected: Option<&str>) -> Value {
        retry_on_deadline("enforcing verdict record", DEADLINE, || {
            let before = lines(self).len();
            let run = self.run(command, true, &[], &[]);
            let decided = run.decided(expected);
            let journal = lines(self);
            match &journal[before..] {
                [] => Err(run),
                [entry] if decided && span_named(entry, "guard.verdict") => Ok(entry.clone()),
                entries => {
                    panic!("expected one guard.verdict from a decided run: {run}: {entries:?}")
                }
            }
        })
    }

    /// Run one shadow child and check the spans it appended.
    fn shadow_attempt(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) -> (Run, bool) {
        let before = lines(self).len();
        let run = self.run(command, true, args, extra);
        run.assert_silent();
        let recorded = completed_shadow(&lines(self)[before..], &run);
        (run, recorded)
    }

    fn recording(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) {
        retry_on_deadline("completed shadow record", DEADLINE, || {
            let (run, recorded) = self.shadow_attempt(command, args, extra);
            if recorded {
                Ok(())
            } else {
                Err(run)
            }
        });
    }

    /// The real hook, with this build as its daemon; checks its decision.
    fn hook(&self, command: &str, expected: &str, extra: &[(&str, &str)]) {
        let run = Running::spawn(self.hook_cmd(extra), &self.input(command)).output();
        assert_eq!(Self::decision(&run), expected, "hook run: {run}");
    }

    /// Check the Bash decision and both journal spans from one invocation.
    fn hook_recording(&self, command: &str, expected: &str) {
        retry_on_deadline("completed shadow record from the hook", DEADLINE, || {
            let before = lines(self).len();
            let run = Running::spawn(self.hook_cmd(&[]), &self.input(command)).output();
            assert_eq!(Self::decision(&run), expected, "hook run: {run}");
            let journal = lines(self);
            let entries = &journal[before..];
            if completed_shadow(entries, &run) {
                assert!(
                    entries
                        .iter()
                        .any(|entry| span_named(entry, "guard.verdict")),
                    "missing guard.verdict from the hook invocation: {run}: {entries:?}"
                );
                Ok(())
            } else {
                Err(run)
            }
        });
    }

    /// The real hook's command, with this build as its daemon.
    fn hook_cmd(&self, extra: &[(&str, &str)]) -> Command {
        let mut cmd = self.base("bash", true);
        cmd.arg(HOOK).env("LOOM_DAEMON_SELF_BIN", BIN);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd
    }

    /// The hook's decision: it exits 0, and its stdout is empty (allow) or
    /// one JSON object.
    fn decision(run: &Run) -> String {
        assert!(run.out.status.success(), "hook run: {run}");
        let stdout = String::from_utf8_lossy(&run.out.stdout);
        if stdout.trim().is_empty() {
            return "allow".into();
        }
        let v: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("hook output is not one JSON object ({e}): {run}"));
        v["hookSpecificOutput"]["permissionDecision"]
            .as_str()
            .unwrap_or_else(|| panic!("missing Bash permissionDecision: {run}"))
            .to_string()
    }

    /// Every `guard.shadow` span, completed or deadline.
    fn spans(&self) -> Vec<Value> {
        lines(self)
            .into_iter()
            .filter(|entry| span_named(entry, "guard.shadow"))
            .collect()
    }

    /// The completed `guard.shadow` records. A deadline record is not one:
    /// it is what the deadline made of an evaluation it ended, not a record
    /// the guard decided to write. Tests that expect no evaluation check
    /// [`Fixture::spans`] instead.
    fn records(&self) -> Vec<Value> {
        self.spans().into_iter().filter(is_completed).collect()
    }
}

fn span_named(entry: &Value, name: &str) -> bool {
    entry["span"]["name"] == name
}

/// One invocation can append at most one shadow span, even when it hits the deadline.
fn completed_shadow(entries: &[Value], run: &Run) -> bool {
    let mut spans = entries
        .iter()
        .filter(|entry| span_named(entry, "guard.shadow"));
    let span = spans.next();
    assert!(
        spans.next().is_none(),
        "more than one shadow span from one child: {run}: {entries:?}"
    );
    span.is_some_and(is_completed)
}

/// Whether a `guard.shadow` span is a completed record.
fn is_completed(span: &Value) -> bool {
    attrs(span).get("loom.guard.deadline").is_none()
}

/// The span's attribute map, wherever the journal entry nests it: found by
/// a key every completed record carries, or the deadline marker.
fn attrs(record: &Value) -> &serde_json::Map<String, Value> {
    fn find(v: &Value) -> Option<&serde_json::Map<String, Value>> {
        match v {
            Value::Object(m) => {
                if let Some(Value::Object(a)) = m.get("attributes") {
                    if a.contains_key("loom.guard.parse") || a.contains_key("loom.guard.deadline") {
                        return Some(a);
                    }
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    find(record).unwrap_or_else(|| panic!("no attributes in {record}"))
}

/// Every journal line, guard records or not.
fn lines(f: &Fixture) -> Vec<Value> {
    let journal = f.journal();
    let body = match std::fs::read_to_string(&journal) {
        Ok(body) => body,
        Err(e) if e.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(e) => panic!("cannot read journal {}: {e}", journal.display()),
    };
    body.lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect()
}

/// `loom-daemon guard bash --shadow` on `command`, traced, with the
/// evaluation stalled inside the crate's config read: `.loom/config.json`
/// is a FIFO the test holds closed, and the project tier has already
/// decided the shadow and the probability so the daemon does not open it
/// first (`project` is that file's content).
fn stalled_shadow(command: &str, deadline_ms: &str, project: &str) -> (Running, PathBuf, Fixture) {
    let f = Fixture::new();
    std::fs::create_dir_all(f.repo().join(".loom")).unwrap();
    std::fs::create_dir_all(f.repo().join(".loom-project")).unwrap();
    std::fs::write(f.repo().join(".loom-project/project.json"), project).unwrap();
    let fifo = f.repo().join(".loom/config.json");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let mut cmd = f.base(BIN, true);
    cmd.args(["guard", "bash", "--shadow", "--deadline-ms", deadline_ms]);
    (Running::spawn(cmd, &f.input(command)), fifo, f)
}

fn force_push_main() -> String {
    // Assembled so this file never holds the literal phrase a guard scans for.
    format!("git push --force origin {}", "main")
}

/// The project tier for [`stalled_shadow`]: the shadow on, sampling at 0.05.
const SHADOW_ON: &str = r#"{"guards":{"rustShadow":true,"rustShadowSample":0.05}}"#;

#[test]
fn enforcing_mode_prints_the_hook_contract_and_exits_decided() {
    let f = Fixture::new();
    f.deciding(&format!("rm -rf {}", "/"), false, Some("deny"));
    f.deciding("git status", false, None);
}

/// #17242: a deny, and an allow where a log-mode rule fired, each leave one
/// `guard.verdict` record without the command; a plain allow leaves none.
#[test]
fn enforcing_mode_records_what_it_denies_and_what_a_log_rule_allowed() {
    let f = Fixture::new();
    f.deciding("git status", true, None);
    assert!(!f.journal().exists());
    let deny = format!("{} # token=s3cr3t-value", force_push_main());
    let denied = f.enforcing_recording(&deny, Some("deny"));
    let logged = format!("docker system {} -af", "prune");
    let allowed = f.enforcing_recording(&logged, None);
    let a = attrs(&denied);
    assert_eq!(a["loom.guard.verdict"], "deny");
    assert_eq!(a["loom.guard.category"], "catastrophic");
    assert_eq!(a["loom.guard.command_sha"], command_sha(deny.as_bytes()).as_str());
    let a = attrs(&allowed);
    assert_eq!(a["loom.guard.verdict"], "allow");
    assert_eq!(a["loom.guard.would"], "deny");
    assert_eq!(a["loom.guard.rule"], "catastrophic:docker-system-prune");
    let body = std::fs::read_to_string(f.journal()).unwrap();
    assert!(!body.contains("guard.shadow") && !body.contains("s3cr3t"), "{body}");
}

/// #17242: the deadline is not an allow. It exits 0, with nothing printed.
#[test]
fn an_enforcing_run_past_its_deadline_does_not_claim_a_decision() {
    let f = Fixture::new();
    let mut cmd = f.base(BIN, true);
    cmd.args(["guard", "bash", "--deadline-ms", "0"]);
    let start = Instant::now();
    let mut child = cmd.spawn().unwrap();
    // stdin stays open, so the read blocks until the deadline.
    let _stdin = child.stdin.take().unwrap();
    Running { child, start }
        .exit_within(Duration::from_secs(10))
        .assert_silent();
    assert!(!f.journal().exists());
}

#[test]
fn usage_errors_and_bad_input_still_exit_zero() {
    let f = Fixture::new();
    // Claude Code reads exit 2 (clap's usage-error code) as a block.
    let out = f.guard("git status", false, &["--no-such-flag"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    let mut cmd = f.base(BIN, false);
    cmd.args(["guard", "bash"]);
    let out = Fixture::feed(cmd, "not json");
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

#[test]
fn shadow_records_only_by_the_rule_and_prints_nothing() {
    let f = Fixture::new();
    // Clean, agreeing allow: nothing.
    let out = f.guard("git status", true, &["--shadow", "--bash-verdict", "allow"]);
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(f.records().is_empty());

    // Rust enforces a deny (catastrophic tier), bash agrees: recorded, and the
    // enforcing JSON is NOT printed in shadow mode.
    let cmd = format!("{} # token=s3cr3t-value", force_push_main());
    f.recording(
        &cmd,
        &[
            "--shadow",
            "--bash-verdict",
            "deny",
            "--bash-rule",
            r"catastrophic:\bgit\s+push",
        ],
        &[],
    );
    let recs = f.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    let a = attrs(&recs[0]);
    assert_eq!(a["loom.guard.verdict"], "deny");
    assert_eq!(a["loom.guard.bash_verdict"], "deny");
    assert_eq!(a["loom.guard.agree"], "true");
    assert_eq!(a["loom.guard.category"], "catastrophic");
    assert!(a["loom.guard.bash_rule"]
        .as_str()
        .unwrap()
        .starts_with("catastrophic:h"));
    let body = std::fs::read_to_string(f.journal()).unwrap();
    assert!(!body.contains("s3cr3t") && !body.contains("push --force"), "{body}");

    // Bash denies what Rust allows cleanly: a disagreement, recorded.
    f.recording(
        "git status",
        &[
            "--shadow",
            "--bash-verdict",
            "deny",
            "--bash-rule",
            "lifecycle",
        ],
        &[],
    );
    let recs = f.records();
    assert_eq!(recs.len(), 2);
    let a = attrs(&recs[1]);
    assert_eq!(a["loom.guard.verdict"], "allow");
    assert_eq!(a["loom.guard.agree"], "false");
    assert_eq!(a["loom.guard.bash_rule"], "lifecycle");
}

#[test]
fn shadow_outside_a_traced_execution_does_nothing() {
    let f = Fixture::new();
    let out = f.guard(&force_push_main(), false, &["--shadow", "--bash-verdict", "allow"]);
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(!f.journal().exists());
}

#[test]
fn shadow_config_opt_out_is_honoured() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.repo().join(".loom")).unwrap();
    std::fs::write(f.repo().join(".loom/config.json"), r#"{"guards":{"rustShadow":false}}"#)
        .unwrap();
    let run = f.run(&force_push_main(), true, &["--shadow", "--bash-verdict", "allow"], &[]);
    run.assert_silent();
    let spans = f.spans();
    assert!(spans.is_empty(), "shadow disabled by config: {run}: {spans:?}");
}

#[test]
fn repeated_guards_objects_use_the_last_object() {
    let f = Fixture::new();
    let dir = f.repo().join(".loom-project");
    std::fs::create_dir_all(&dir).unwrap();
    let project = dir.join("project.json");
    for first in ["true", "false"] {
        std::fs::write(
            &project,
            format!(r#"{{"guards":{{"rustShadow":{first}}},"guards":{{"rustShadow":false}}}}"#),
        )
        .unwrap();
        // A disagreement would be recorded if the project opt-out were lost.
        let out = f.guard("git status", true, &["--shadow", "--bash-verdict", "ask"]);
        assert!(out.status.success() && out.stdout.is_empty());
        assert!(f.spans().is_empty(), "first rustShadow = {first}");
    }

    // The last object replaces the whole earlier object, including its opt-out.
    std::fs::write(&project, r#"{"guards":{"rustShadow":false},"guards":{"rustShadowSample":1}}"#)
        .unwrap();
    f.recording("git status", &["--shadow", "--bash-verdict", "allow"], &[]);
    let records = f.records();
    assert_eq!(records.len(), 1);
    assert_eq!(attrs(&records[0])["loom.guard.sampled"], "true");
}

#[test]
fn an_invalid_project_probability_preserves_the_opt_out_and_masks_the_legacy_rate() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.repo().join(".loom")).unwrap();
    std::fs::create_dir_all(f.repo().join(".loom-project")).unwrap();
    std::fs::write(f.repo().join(".loom/config.json"), r#"{"guards":{"rustShadowSample":1}}"#)
        .unwrap();
    let project = f.repo().join(".loom-project/project.json");
    std::fs::write(&project, r#"{"guards":{"rustShadow":false,"rustShadowSample":1e400}}"#)
        .unwrap();
    // A disagreement would be recorded even at p=0 if the shadow ran.
    let out = f.guard("git status", true, &["--shadow", "--bash-verdict", "ask"]);
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(f.spans().is_empty());

    for invalid in ["1e400", r#""\ud800""#] {
        std::fs::write(&project, format!(r#"{{"guards":{{"rustShadowSample":{invalid}}}}}"#))
            .unwrap();
        f.recording("git status", &["--shadow", "--bash-verdict", "ask"], &[]);
        let records = f.records();
        assert_eq!(records.len(), 1);
        assert_eq!(attrs(&records[0])["loom.guard.sample_p"], "0");
        assert_eq!(attrs(&records[0])["loom.guard.sampled"], "false");
        std::fs::remove_file(f.journal()).unwrap();
    }
}

#[test]
fn the_process_stops_itself_at_its_deadline() {
    let f = Fixture::new();
    // stdin is never closed, so the read blocks; the deadline ends it. No
    // payload was evaluated, so it leaves no record either.
    let mut cmd = f.base(BIN, true);
    cmd.args(["guard", "bash", "--shadow", "--deadline-ms", "50"]);
    let mut child = cmd.spawn().unwrap();
    let _stdin = child.stdin.take();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no exit at the deadline");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(status.code(), Some(0));
    assert!(lines(&f).is_empty());
}

#[test]
fn a_deadline_during_an_evaluation_leaves_one_deadline_record() {
    // A valid payload, the shadow on, tracing on, a writable journal, and
    // the evaluation stalled in the crate's config read: the deadline ends
    // it and that is the one record the invocation writes. The record's own
    // append is bounded too, so on a loaded runner even this child can
    // leave nothing: it is run again.
    let f = retry_on_deadline("deadline record", DEADLINE, || {
        let (child, _fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "500", SHADOW_ON);
        // A late parent must still measure from spawn. The watchdog is
        // already running while the parent delays entering the wait.
        std::thread::sleep(Duration::from_millis(100));
        let run = child.exit_within(Duration::from_secs(10));
        run.assert_silent();
        assert!(
            run.elapsed >= Duration::from_millis(480) && run.elapsed < Duration::from_secs(5),
            "expected exit near the 500 ms deadline: {run}"
        );
        // The evaluation never completes, so a deadline record is all there
        // can be.
        match lines(&f).as_slice() {
            [] => Err(run),
            [only] if span_named(only, "guard.shadow") && !is_completed(only) => Ok(f),
            all => panic!("expected one deadline span: {run}: {all:?}"),
        }
    });
    let all = lines(&f);
    assert_eq!(all.len(), 1, "one deadline record and nothing else: {all:?}");
    let a = attrs(&all[0]);
    assert_eq!(a["loom.guard.deadline"], "true");
    assert_eq!(a["loom.guard.sample_p"], "0.05");
    assert_eq!(a["loom.role"], "builder");
    assert_eq!(a["loom.guard.command_sha"], command_sha(format!("rm -rf {}", "/").as_bytes()));
    for absent in [
        "loom.guard.verdict",
        "loom.guard.rule",
        "loom.guard.category",
        "loom.guard.would",
        "loom.guard.parse",
        "loom.guard.unresolved",
        "loom.guard.bash_verdict",
        "loom.guard.bash_rule",
        "loom.guard.agree",
        "loom.guard.eval_us",
        "loom.guard.sampled",
    ] {
        assert!(!a.contains_key(absent), "{absent} on a deadline record: {a:?}");
    }
    let body = std::fs::read_to_string(f.journal()).unwrap();
    assert!(!body.contains("rm -rf"), "{body}");
}

/// Release [`stalled_shadow`]'s stall: the config, written through the FIFO
/// once the child has it open for reading, without blocking on that. `None`
/// when the child exited first: the deadline ended it before its config read.
fn release(child: &mut Child, fifo: &Path) -> Option<std::fs::File> {
    let start = Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo)
        {
            Ok(writer) => return Some(writer),
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                if child.try_wait().unwrap().is_some() {
                    return None;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "the evaluation never reached its config read"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("cannot open the config FIFO: {e}"),
        }
    }
}

#[test]
fn a_deadline_after_the_evaluation_leaves_only_the_completed_record() {
    // The same stall, released well before the deadline: the evaluation
    // completes and its record stands alone, with no deadline record beside
    // it when the deadline passes afterwards. On a loaded runner the child
    // can be ended before it reaches the stall, or after it with the record
    // still to append: a run without the completed record is tried again.
    let f = retry_on_deadline("completed shadow record", DEADLINE, || {
        let (mut child, fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "500", SHADOW_ON);
        if let Some(writer) = release(&mut child.child, &fifo) {
            give(writer, b"{}");
        }
        let run = child.exit_within(Duration::from_secs(10));
        run.assert_silent();
        match lines(&f).as_slice() {
            [] => Err(run),
            [only] if span_named(only, "guard.shadow") && is_completed(only) => Ok(f),
            [only] if span_named(only, "guard.shadow") => Err(run),
            all => panic!("expected one shadow span: {run}: {all:?}"),
        }
    });
    let all = lines(&f);
    assert_eq!(all.len(), 1, "{all:?}");
    let a = attrs(&all[0]);
    assert_eq!(a["loom.guard.verdict"], "deny");
    assert!(!a.contains_key("loom.guard.deadline"), "{a:?}");
    // An unusual verdict is recorded whichever way the sample draw went.
    assert_eq!(a["loom.guard.sample_p"], "0.05");
}

#[test]
fn a_deadline_during_an_opted_out_evaluation_leaves_nothing() {
    // The shadow off by config: the daemon returns before any evaluation
    // is under way, so the deadline has nothing to record.
    let (child, _fifo, f) = stalled_shadow(
        &format!("rm -rf {}", "/"),
        "500",
        r#"{"guards":{"rustShadow":false,"rustShadowSample":1}}"#,
    );
    child.exit_within(Duration::from_secs(10)).assert_silent();
    assert!(lines(&f).is_empty());
}

#[test]
fn a_stalled_append_keeps_its_write_grace_and_leaves_no_deadline_record() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.context_file().parent().unwrap()).unwrap();
    // The journal, held locked by this test: the record's append waits on
    // it for the journal's own 1 s budget, which the deadline cuts short.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(f.journal())
        .unwrap();
    held.lock().unwrap();
    let mut cmd = f.base(BIN, true);
    cmd.args(["guard", "bash", "--shadow", "--deadline-ms", "300"]);
    let run = Running::spawn(cmd, &f.input(&format!("rm -rf {}", "/")))
        .exit_within(Duration::from_secs(5));
    run.assert_silent();
    assert!(
        run.elapsed < Duration::from_millis(950),
        "the child ran past the watchdog's write grace: {run}"
    );
    assert!(lines(&f).is_empty());
}

#[test]
fn a_deadline_record_whose_append_stalls_is_bounded_by_the_write_grace() {
    let (child, _fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "300", SHADOW_ON);
    std::fs::create_dir_all(f.context_file().parent().unwrap()).unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(f.journal())
        .unwrap();
    held.lock().unwrap();
    let run = child.exit_within(Duration::from_secs(5));
    run.assert_silent();
    assert!(
        run.elapsed < Duration::from_millis(950),
        "the deadline record's append outran its grace: {run}"
    );
    assert!(lines(&f).is_empty());
}

#[test]
fn a_deadline_record_that_cannot_be_journalled_still_exits_zero() {
    let (child, _fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "500", SHADOW_ON);
    // The journal path is a directory: every append fails.
    std::fs::create_dir_all(f.journal()).unwrap();
    child.exit_within(Duration::from_secs(10)).assert_silent();
}

#[test]
fn a_configured_probability_samples_every_completed_evaluation() {
    let f = Fixture::new();
    // p = 1 by env: a clean agreeing allow is recorded, as a sample member.
    f.recording(
        "git status",
        &["--shadow", "--bash-verdict", "allow"],
        &[("LOOM_GUARD_RUST_SHADOW_SAMPLE", "1")],
    );
    let recs = f.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    let a = attrs(&recs[0]);
    assert_eq!(a["loom.guard.verdict"], "allow");
    assert_eq!(a["loom.guard.bash_verdict"], "allow");
    assert_eq!(a["loom.guard.agree"], "true");
    assert_eq!(a["loom.guard.parse"], "understood");
    assert_eq!(a["loom.guard.sampled"], "true");
    assert_eq!(a["loom.guard.sample_p"], "1");
    assert!(a["loom.guard.eval_us"]
        .as_str()
        .is_some_and(|t| t.parse::<u64>().is_ok()));
    for absent in [
        "loom.guard.rule",
        "loom.guard.category",
        "loom.guard.would",
        "loom.guard.unresolved",
        "loom.guard.bash_rule",
        "loom.guard.deadline",
    ] {
        assert!(!a.contains_key(absent), "{absent}: {a:?}");
    }
    // An unusual evaluation is selected by the same rule, and still
    // carries its verdict.
    f.recording(
        &format!("rm -rf {}", "/"),
        &["--shadow", "--bash-verdict", "deny"],
        &[("LOOM_GUARD_RUST_SHADOW_SAMPLE", "1")],
    );
    let recs = f.records();
    assert_eq!(recs.len(), 2, "{recs:?}");
    let a = attrs(&recs[1]);
    assert_eq!(a["loom.guard.verdict"], "deny");
    assert_eq!(a["loom.guard.sampled"], "true");
    assert_eq!(a["loom.guard.sample_p"], "1");
}

#[test]
fn without_a_probability_the_recording_rule_is_what_it_was() {
    let f = Fixture::new();
    // Unset: a clean allow writes nothing; an unusual call is recorded as
    // no member.
    let out = f.guard("git status", true, &["--shadow", "--bash-verdict", "allow"]);
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(f.records().is_empty());
    f.recording(&format!("rm -rf {}", "/"), &["--shadow", "--bash-verdict", "deny"], &[]);
    let recs = f.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    let a = attrs(&recs[0]);
    assert_eq!(a["loom.guard.sampled"], "false");
    assert_eq!(a["loom.guard.sample_p"], "0");
    // Zero, malformed and out of range, by env and by config, each mean no
    // sampling: a clean allow writes nothing under every one of them.
    std::fs::remove_file(f.journal()).unwrap();
    std::fs::create_dir_all(f.repo().join(".loom")).unwrap();
    let cases: [(Option<&str>, Option<&str>); 9] = [
        (Some("0"), None),
        (Some("high"), None),
        (Some("1.5"), None),
        (Some("-0.1"), None),
        (Some(""), None),
        (None, Some(r#"{"guards":{"rustShadowSample":0}}"#)),
        (None, Some(r#"{"guards":{"rustShadowSample":"5%"}}"#)),
        (None, Some(r#"{"guards":{"rustShadowSample":2}}"#)),
        // The env var decides first: zero beats a config probability.
        (Some("0"), Some(r#"{"guards":{"rustShadowSample":1}}"#)),
    ];
    for (env, config) in cases {
        let extra: Vec<(&str, &str)> = env
            .map(|v| vec![("LOOM_GUARD_RUST_SHADOW_SAMPLE", v)])
            .unwrap_or_default();
        if let Some(json) = config {
            std::fs::write(f.repo().join(".loom/config.json"), json).unwrap();
        } else if f.repo().join(".loom/config.json").exists() {
            std::fs::remove_file(f.repo().join(".loom/config.json")).unwrap();
        }
        let out = f.guard_with("git status", &["--shadow", "--bash-verdict", "allow"], &extra);
        assert!(out.status.success() && out.stdout.is_empty(), "{env:?} {config:?}");
        assert!(f.records().is_empty(), "sampled under {env:?} {config:?}");
    }
}

#[test]
fn the_probability_is_read_from_repo_config_and_the_project_tier_beats_the_legacy_one() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.repo().join(".loom")).unwrap();
    std::fs::write(f.repo().join(".loom/config.json"), r#"{"guards":{"rustShadowSample":1}}"#)
        .unwrap();
    f.recording("git status", &["--shadow", "--bash-verdict", "allow"], &[]);
    let recs = f.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(attrs(&recs[0])["loom.guard.sample_p"], "1");
    // The project tier decides first, a string counting like a number: were
    // the legacy tier read instead, no record or one at 0.25 would appear.
    std::fs::create_dir_all(f.repo().join(".loom-project")).unwrap();
    std::fs::write(f.repo().join(".loom/config.json"), r#"{"guards":{"rustShadowSample":0.25}}"#)
        .unwrap();
    std::fs::write(
        f.repo().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadowSample":"1"}}"#,
    )
    .unwrap();
    f.recording("git status", &["--shadow", "--bash-verdict", "allow"], &[]);
    let recs = f.records();
    assert_eq!(recs.len(), 2, "{recs:?}");
    assert_eq!(attrs(&recs[1])["loom.guard.sample_p"], "1");
    // A present override wins even if it cannot be parsed. Both config tiers
    // enable sampling here, so falling through would record another clean call.
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    for value in [
        OsStr::new("0"),
        OsStr::new("bad"),
        OsStr::new("1.5"),
        OsStr::from_bytes(b"\xff"),
    ] {
        let mut cmd = f.base(BIN, true);
        cmd.env("LOOM_GUARD_RUST_SHADOW_SAMPLE", value).args([
            "guard",
            "bash",
            "--shadow",
            "--bash-verdict",
            "allow",
        ]);
        let out = Fixture::feed(cmd, &f.input("git status"));
        assert!(out.status.success() && out.stdout.is_empty());
        assert_eq!(f.records().len(), 2, "sampled under env {value:?}");
    }
}

/// `1.0000000000000001` rounds to `1.0` as an `f64`. It is out of range all
/// the same, by the env override and by project config, so it samples nothing.
#[test]
fn a_probability_just_above_one_disables_sampling() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.repo().join(".loom-project")).unwrap();
    let project = f.repo().join(".loom-project/project.json");
    let args = ["--shadow", "--bash-verdict", "allow"];
    let env = [("LOOM_GUARD_RUST_SHADOW_SAMPLE", "1.0000000000000001")];
    let out = f.guard_with("git status", &args, &env);
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(f.records().is_empty(), "sampled under {env:?}");
    for value in ["1.0000000000000001", r#""1.0000000000000001""#] {
        std::fs::write(&project, format!(r#"{{"guards":{{"rustShadowSample":{value}}}}}"#))
            .unwrap();
        let out = f.guard("git status", true, &args);
        assert!(out.status.success() && out.stdout.is_empty());
        assert!(f.records().is_empty(), "sampled under project {value}");
    }
}

#[test]
fn a_partial_probability_selects_the_same_command_both_ways() {
    // p = 0.5: run the same clean command 60 times. Count every child once.
    // A late observation alone cannot tell a skipped draw from a timeout,
    // and redrawing only on absence would overcount recordings.
    const RUNS: usize = 60;
    let f = Fixture::new();
    let mut runs = Vec::new();
    let mut recorded = 0;
    for _ in 0..RUNS {
        let (run, wrote_record) = f.shadow_attempt(
            "git status",
            &["--shadow", "--bash-verdict", "allow"],
            &[("LOOM_GUARD_RUST_SHADOW_SAMPLE", "0.5")],
        );
        runs.push(run);
        recorded += usize::from(wrote_record);
    }
    assert!(
        (12..=48).contains(&recorded),
        "{recorded} of {RUNS} recorded: the draw is not a coin per invocation; children:\n{}",
        runs.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
    let recs = f.records();
    assert_eq!(recs.len(), recorded, "one record per recording draw: {recs:?}");
    assert!(recs
        .iter()
        .all(|r| attrs(r)["loom.guard.sampled"] == "true"));
}

#[test]
fn an_inherited_huge_deadline_is_clamped() {
    let f = Fixture::new();
    // An hour asked for by env: the process must still stop near the 500 ms
    // cap, or an inherited value would remove the hook's hang protection.
    let mut cmd = f.base(BIN, true);
    cmd.env("LOOM_GUARD_SHADOW_DEADLINE_MS", "3600000")
        .args(["guard", "bash", "--shadow"]);
    let mut child = cmd.spawn().unwrap();
    let _stdin = child.stdin.take();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            panic!("deadline not clamped: still running after 5 s");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_malformed_env_deadline_still_evaluates() {
    let f = Fixture::new();
    // Make stdin readable before the child's fallback watchdog starts.
    let input = f.root.path().join("deny.json");
    std::fs::write(&input, f.input(&format!("rm -rf {}", "/"))).unwrap();
    let mut cmd = f.base(BIN, false);
    cmd.env("LOOM_GUARD_SHADOW_DEADLINE_MS", "not-a-number")
        .args(["guard", "bash"]);

    retry_on_deadline("decision", DEADLINE, || {
        cmd.stdin(std::fs::File::open(&input).unwrap());
        let start = Instant::now();
        let out = cmd.output().unwrap();
        let run = Run {
            out,
            elapsed: start.elapsed(),
        };
        run.decided(Some("deny")).then_some(()).ok_or(run)
    });
}

#[test]
fn hook_keeps_the_bash_verdict_and_records_beside_it() {
    let f = Fixture::new();
    // Bash denies; the shadow records with bash's verdict, beside bash's own
    // guard.verdict span.
    f.hook_recording(&force_push_main(), "deny");
    let recs = f.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    let a = attrs(&recs[0]);
    assert_eq!(a["loom.guard.bash_verdict"], "deny");
    assert_eq!(a["loom.role"], "builder");

    // A clean allow both agree on: the verdict is unchanged and nothing lands.
    std::fs::remove_file(f.journal()).unwrap();
    f.hook("git status", "allow", &[]);
    assert!(f.records().is_empty());

    // The env opt-out stops the spawn. The call above may have left a
    // deadline span, so only what this one adds counts.
    let before = f.spans();
    f.hook(&force_push_main(), "deny", &[("LOOM_GUARD_RUST_SHADOW", "0")]);
    assert_eq!(f.spans(), before);
}
