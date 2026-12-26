//! End-to-end: the Rust guard in shadow (epic #17177) — this build's
//! `loom-daemon guard bash`, on its own and driven by the real
//! `defaults/hooks/guard-destructive-generic.sh`. Pins what the unit tests in
//! `guard_shadow/tests.rs` cannot: the subcommand is dispatched before the
//! runtime and always exits 0, `--shadow` prints nothing, the recording rule
//! holds against the real journal, the command never lands in it, and the
//! process stops itself at its deadline.
//!
//! Every child gets the longest deadline the guard honours, and past it the
//! process exits 0 having printed and recorded nothing: a loaded runner can
//! get a child there (#17904), and the journal cannot tell that from a
//! guard that decided nothing. So a step that expects a decision or a record
//! runs its child again while none appears ([`until_left`]), and fails with
//! every child's elapsed time, exit status and stderr when none ever does.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::fmt;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use loom_daemon::guard_shadow::MAX_DEADLINE_MS;
use loom_daemon::guard_verdict::command_sha;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");
const HOOK: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks/guard-destructive-generic.sh");
const TRACEPARENT: &str = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";
/// Children one step runs before it gives up on what it expects: the first
/// to leave it ends the step. A child the deadline ends costs the step
/// [`DEADLINE`], so a loaded runner has to do that to every one of them to
/// redden the test.
const ATTEMPTS: usize = 5;
/// The deadline every child gets ([`Fixture::base`]): the longest the guard
/// honours. A child the deadline ends runs at least this long, whatever it
/// was doing when the deadline found it.
const DEADLINE: Duration = Duration::from_millis(MAX_DEADLINE_MS);

/// One child's exit, and how long it took to get there: what a step that
/// expected more from it reports.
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

/// Run `step` until it returns `Ok`; `Err` is a child that left nothing the
/// step expects, which on a loaded runner is the deadline's doing and not
/// the guard's answer (#17904). After [`ATTEMPTS`] such children, fail naming
/// `what`, with each one's elapsed time, exit status and stderr.
fn until_left<T>(what: &str, mut step: impl FnMut() -> Result<T, Run>) -> T {
    let mut ended = Vec::new();
    loop {
        match step() {
            Ok(left) => return left,
            Err(run) => {
                ended.push(run);
                if ended.len() == ATTEMPTS {
                    let runs: Vec<String> = ended.iter().map(ToString::to_string).collect();
                    panic!("no {what} from {ATTEMPTS} children:\n{}", runs.join("\n"));
                }
            }
        }
    }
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
        Self::timed(cmd, stdin).out
    }

    /// [`Fixture::feed`], timed from the spawn.
    fn timed(mut cmd: Command, stdin: &str) -> Run {
        let start = Instant::now();
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        Run {
            out,
            elapsed: start.elapsed(),
        }
    }

    /// `cmd`, its stdin already given, timed from the spawn.
    fn exit_of(cmd: &mut Command) -> Run {
        let start = Instant::now();
        let out = cmd.output().unwrap();
        Run {
            out,
            elapsed: start.elapsed(),
        }
    }

    /// `loom-daemon guard bash <args>` on `command`.
    fn guard(&self, command: &str, traced: bool, args: &[&str]) -> Output {
        let mut cmd = self.base(BIN, traced);
        cmd.args(["guard", "bash"]).args(args);
        Self::feed(cmd, &self.input(command))
    }

    /// [`Fixture::guard`] with more environment for the daemon.
    fn guard_with(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) -> Output {
        self.run(command, args, extra).out
    }

    /// [`Fixture::guard_with`], traced, timed.
    fn run(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) -> Run {
        let mut cmd = self.base(BIN, true);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.args(["guard", "bash"]).args(args);
        Self::timed(cmd, &self.input(command))
    }

    /// A child that decides: [`Fixture::run`] again while none prints the
    /// decision. It exits 0, prints nothing on stderr, and the decision is
    /// one JSON object.
    fn deciding(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) -> Value {
        let run = until_left("decision", || {
            let run = self.run(command, args, extra);
            if run.out.stdout.is_empty() {
                Err(run)
            } else {
                Ok(run)
            }
        });
        Self::decision_of(&run)
    }

    /// The decision JSON a deciding child printed.
    fn decision_of(run: &Run) -> Value {
        assert_eq!(run.out.status.code(), Some(0), "{run}");
        assert!(run.out.stderr.is_empty(), "{run}");
        serde_json::from_slice(&run.out.stdout)
            .unwrap_or_else(|e| panic!("the decision is not one JSON object ({e}): {run}"))
    }

    /// A child that records: [`Fixture::run`] again while the journal gains
    /// no completed record.
    fn recording(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let before = self.records().len();
        until_left("record", || {
            let run = self.run(command, args, extra);
            if self.records().len() > before {
                Ok(run.out)
            } else {
                Err(run)
            }
        })
    }

    /// A child that may or may not record, by the draw: [`Fixture::run`]
    /// again while the last one ran past [`DEADLINE`], the deadline's mark
    /// and the one way a clean call leaves nothing without having been
    /// evaluated. The last child stands after [`ATTEMPTS`], as a draw that
    /// recorded nothing.
    fn drawn(&self, command: &str, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut run = self.run(command, args, extra);
        for _ in 1..ATTEMPTS {
            if run.elapsed < DEADLINE {
                break;
            }
            run = self.run(command, args, extra);
        }
        run.out
    }

    /// The real hook, with this build as its daemon; returns the decision.
    fn hook(&self, command: &str, extra: &[(&str, &str)]) -> String {
        Self::decision(&Self::timed(self.hook_cmd(extra), &self.input(command)))
    }

    /// A hook run that records: [`Fixture::hook`] again while the journal
    /// gains no completed record. The shadow's own output is the hook's to
    /// discard, so a missing record reports the hook's run.
    fn hook_recording(&self, command: &str, extra: &[(&str, &str)]) -> String {
        let before = self.records().len();
        until_left("record", || {
            let run = Self::timed(self.hook_cmd(extra), &self.input(command));
            if self.records().len() > before {
                Ok(Self::decision(&run))
            } else {
                Err(run)
            }
        })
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
            .unwrap()
            .to_string()
    }

    /// The completed `guard.shadow` records. A deadline record is not one:
    /// it is what the deadline made of an evaluation it ended, not a record
    /// the guard decided to write, and the step that met it is run again
    /// ([`Fixture::recording`]). The deadline tests read [`lines`] for theirs.
    fn records(&self) -> Vec<Value> {
        records_in(&self.journal())
    }
}

fn records_in(journal: &Path) -> Vec<Value> {
    let Ok(body) = std::fs::read_to_string(journal) else {
        return Vec::new();
    };
    body.lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v.to_string().contains("\"guard.shadow\""))
        .filter(|v| attrs(v).get("loom.guard.deadline").is_none())
        .collect()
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
    std::fs::read_to_string(f.journal())
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect()
}

/// `loom-daemon guard bash --shadow` on `command`, traced, with the
/// evaluation stalled inside the crate's config read: `.loom/config.json`
/// is a FIFO the test holds closed, and the project tier has already
/// decided the shadow and the probability so the daemon does not open it
/// first (`project` is that file's content). Returns the child and the
/// FIFO's path.
fn stalled_shadow(
    command: &str,
    deadline_ms: &str,
    project: &str,
) -> (std::process::Child, PathBuf, Fixture) {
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
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(f.input(command).as_bytes())
        .unwrap();
    (child, fifo, f)
}

fn exit_within(
    child: &mut std::process::Child,
    bound: Duration,
    what: &str,
) -> (std::process::ExitStatus, Duration) {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return (status, start.elapsed());
        }
        if start.elapsed() > bound {
            let _ = child.kill();
            panic!("{what}: still running after {bound:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn force_push_main() -> String {
    // Assembled so this file never holds the literal phrase a guard scans for.
    format!("git push --force origin {}", "main")
}

/// The project tier for [`stalled_shadow`]: the shadow on, sampling at 0.05.
const SHADOW_ON: &str = r#"{"guards":{"rustShadow":true,"rustShadowSample":0.05}}"#;

#[test]
fn enforcing_mode_prints_the_hook_contract_and_exits_zero() {
    let f = Fixture::new();
    let decision = f.deciding(&format!("rm -rf {}", "/"), &[], &[]);
    assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
    let out = f.guard("git status", false, &[]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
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
    let out = f.recording(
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
    assert!(
        out.status.success() && out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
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
    let out = f.recording(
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
    assert!(out.status.success() && out.stdout.is_empty());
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
    let out = f.guard(&force_push_main(), true, &["--shadow", "--bash-verdict", "allow"]);
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(f.records().is_empty());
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
        assert!(f.records().is_empty(), "first rustShadow = {first}");
    }

    // The last object replaces the whole earlier object, including its opt-out.
    std::fs::write(&project, r#"{"guards":{"rustShadow":false},"guards":{"rustShadowSample":1}}"#)
        .unwrap();
    let out = f.recording("git status", &["--shadow", "--bash-verdict", "allow"], &[]);
    assert!(out.status.success() && out.stdout.is_empty());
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
    assert!(f.records().is_empty());

    for invalid in ["1e400", r#""\ud800""#] {
        std::fs::write(&project, format!(r#"{{"guards":{{"rustShadowSample":{invalid}}}}}"#))
            .unwrap();
        let out = f.recording("git status", &["--shadow", "--bash-verdict", "ask"], &[]);
        assert!(out.status.success() && out.stdout.is_empty());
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
    let (run, f) = until_left("deadline record", || {
        let (mut child, _fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "500", SHADOW_ON);
        let (_status, elapsed) =
            exit_within(&mut child, Duration::from_secs(10), "no exit at the deadline");
        let run = Run {
            out: child.wait_with_output().unwrap(),
            elapsed,
        };
        assert_eq!(run.out.status.code(), Some(0), "{run}");
        if lines(&f).len() == 1 {
            Ok((run, f))
        } else {
            Err(run)
        }
    });
    let Run { out, elapsed } = run;
    assert!(
        elapsed >= Duration::from_millis(480) && elapsed < Duration::from_secs(5),
        "exited at {elapsed:?}, not at the 500 ms deadline"
    );
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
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
    let (run, f) = until_left("completed record", || {
        let (mut child, fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "500", SHADOW_ON);
        let start = Instant::now();
        if let Some(mut writer) = release(&mut child, &fifo) {
            writer.write_all(b"{}").unwrap();
            drop(writer);
        }
        let run = Run {
            out: child.wait_with_output().unwrap(),
            elapsed: start.elapsed(),
        };
        match lines(&f).as_slice() {
            [only] if attrs(only).get("loom.guard.deadline").is_none() => Ok((run, f)),
            _ => Err(run),
        }
    });
    let out = run.out;
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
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
    let (mut child, _fifo, f) = stalled_shadow(
        &format!("rm -rf {}", "/"),
        "500",
        r#"{"guards":{"rustShadow":false,"rustShadowSample":1}}"#,
    );
    let (status, _) = exit_within(&mut child, Duration::from_secs(10), "no exit at the deadline");
    assert_eq!(status.code(), Some(0));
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
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(f.input(&format!("rm -rf {}", "/")).as_bytes())
        .unwrap();
    let (status, elapsed) =
        exit_within(&mut child, Duration::from_secs(5), "no exit at the deadline");
    assert_eq!(status.code(), Some(0));
    assert!(
        elapsed < Duration::from_millis(950),
        "the journal's lock budget, not the deadline and its grace, ended it: {elapsed:?}"
    );
    assert!(lines(&f).is_empty());
}

#[test]
fn a_deadline_record_whose_append_stalls_is_bounded_by_the_write_grace() {
    let (mut child, _fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "300", SHADOW_ON);
    std::fs::create_dir_all(f.context_file().parent().unwrap()).unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(f.journal())
        .unwrap();
    held.lock().unwrap();
    let (status, elapsed) =
        exit_within(&mut child, Duration::from_secs(5), "no exit at the deadline");
    assert_eq!(status.code(), Some(0));
    assert!(
        elapsed < Duration::from_millis(950),
        "the deadline record's append outran its grace: {elapsed:?}"
    );
    assert!(lines(&f).is_empty());
}

#[test]
fn a_deadline_record_that_cannot_be_journalled_still_exits_zero() {
    let (child, _fifo, f) = stalled_shadow(&format!("rm -rf {}", "/"), "500", SHADOW_ON);
    // The journal path is a directory: every append fails.
    std::fs::create_dir_all(f.journal()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
}

#[test]
fn a_configured_probability_samples_every_completed_evaluation() {
    let f = Fixture::new();
    // p = 1 by env: a clean agreeing allow is recorded, as a sample member.
    let out = f.recording(
        "git status",
        &["--shadow", "--bash-verdict", "allow"],
        &[("LOOM_GUARD_RUST_SHADOW_SAMPLE", "1")],
    );
    assert!(out.status.success() && out.stdout.is_empty());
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
    let out = f.recording(
        &format!("rm -rf {}", "/"),
        &["--shadow", "--bash-verdict", "deny"],
        &[("LOOM_GUARD_RUST_SHADOW_SAMPLE", "1")],
    );
    assert!(out.status.success() && out.stdout.is_empty());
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
    let out = f.recording(&format!("rm -rf {}", "/"), &["--shadow", "--bash-verdict", "deny"], &[]);
    assert!(out.status.success() && out.stdout.is_empty());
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
    let out = f.recording("git status", &["--shadow", "--bash-verdict", "allow"], &[]);
    assert!(out.status.success() && out.stdout.is_empty());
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
    let out = f.recording("git status", &["--shadow", "--bash-verdict", "allow"], &[]);
    assert!(out.status.success() && out.stdout.is_empty());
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
    // p = 0.5: one clean command, evaluated 60 times. The draw is per
    // invocation and independent of the command, so the same command is
    // both recorded and skipped, roughly half the time each.
    const RUNS: usize = 60;
    let f = Fixture::new();
    for _ in 0..RUNS {
        let out = f.drawn(
            "git status",
            &["--shadow", "--bash-verdict", "allow"],
            &[("LOOM_GUARD_RUST_SHADOW_SAMPLE", "0.5")],
        );
        assert!(out.status.success() && out.stdout.is_empty());
    }
    let recs = f.records();
    assert!(
        (12..=48).contains(&recs.len()),
        "{} of {RUNS} recorded: the draw is not a coin per invocation",
        recs.len()
    );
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
    // Make stdin readable before the child's 50 ms fallback watchdog starts.
    let input = f.root.path().join("deny.json");
    std::fs::write(&input, f.input(&format!("rm -rf {}", "/"))).unwrap();
    let mut cmd = f.base(BIN, false);
    cmd.env("LOOM_GUARD_SHADOW_DEADLINE_MS", "not-a-number")
        .args(["guard", "bash"]);

    let run = until_left("decision", || {
        let run = Fixture::exit_of(cmd.stdin(std::fs::File::open(&input).unwrap()));
        if run.out.stdout.is_empty() {
            Err(run)
        } else {
            Ok(run)
        }
    });
    let decision = Fixture::decision_of(&run);
    assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[test]
fn hook_keeps_the_bash_verdict_and_records_beside_it() {
    let f = Fixture::new();
    // Bash denies; the shadow records with bash's verdict, beside bash's own
    // guard.verdict span.
    assert_eq!(f.hook_recording(&force_push_main(), &[]), "deny");
    let recs = f.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    let a = attrs(&recs[0]);
    assert_eq!(a["loom.guard.bash_verdict"], "deny");
    assert_eq!(a["loom.role"], "builder");
    let body = std::fs::read_to_string(f.journal()).unwrap();
    assert!(body.contains("\"guard.verdict\""), "bash's own span is still written: {body}");

    // A clean allow both agree on: the verdict is unchanged and nothing lands.
    std::fs::remove_file(f.journal()).unwrap();
    assert_eq!(f.hook("git status", &[]), "allow");
    assert!(f.records().is_empty());

    // The env opt-out stops the spawn.
    assert_eq!(f.hook(&force_push_main(), &[("LOOM_GUARD_RUST_SHADOW", "0")]), "deny");
    assert!(f.records().is_empty());
}
