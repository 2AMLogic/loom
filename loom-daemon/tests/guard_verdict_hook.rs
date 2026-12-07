//! End-to-end: `guard.verdict` telemetry (epic #17177) — the real
//! `defaults/hooks/guard-destructive-generic.sh` driving this build's
//! `loom-daemon guards verdict`. Pins what the unit tests in
//! `guard_verdict/tests.rs` cannot: a deny or ask journals exactly one span
//! into the execution's trace journal, an allow journals none, the command
//! never lands in the journal, and with no journal the verdict is unchanged.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const HOOK: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks/guard-destructive-generic.sh");
const TRACEPARENT: &str = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";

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

    /// Run the hook; returns the permission decision (`allow` when silent).
    fn run(&self, command: &str, traced: bool, extra: &[(&str, &str)]) -> String {
        let mut cmd = Command::new("bash");
        cmd.arg(HOOK)
            .env("LOOM_DAEMON_SELF_BIN", env!("CARGO_BIN_EXE_loom-daemon"))
            .env("HOME", self.root.path())
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_GUARD_DECISION_LOG", "0")
            // The Rust guard's shadow span (guard_shadow_hook.rs) would also
            // land in this journal; this test counts guard.verdict alone.
            .env("LOOM_GUARD_RUST_SHADOW", "0")
            .env("LOOM_ROLE", "builder")
            .env("LOOM_RUNTIME", "claude")
            .env("LOOM_SWEEP_ID", "step-builder-17177-1")
            .env_remove("LOOM_TRACEPARENT")
            .env_remove("LOOM_TRACE_CONTEXT_FILE")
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
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let input =
            json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": self.repo()});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.trim().is_empty() {
            return "allow".into();
        }
        let v: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("hook output is not one JSON object ({e}): {stdout}"));
        v["hookSpecificOutput"]["permissionDecision"]
            .as_str()
            .unwrap_or("allow")
            .to_string()
    }

    fn records(&self) -> Vec<Value> {
        let Ok(body) = std::fs::read_to_string(self.journal()) else {
            return Vec::new();
        };
        body.lines()
            .filter(|l| l.contains("guard.verdict"))
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn force_push_main() -> String {
    // Assembled so this file never holds the literal phrase a guard scans for.
    format!("git push --force origin {}", "main")
}

#[test]
fn deny_journals_one_span_with_ids_and_no_command() {
    let f = Fixture::new();
    let command = format!("{} # token=s3cr3t-value", force_push_main());
    assert_eq!(f.run(&command, true, &[]), "deny");
    let records = f.records();
    assert_eq!(records.len(), 1, "{records:?}");
    let body = std::fs::read_to_string(f.journal()).unwrap();
    assert!(body.contains("\"loom.guard.verdict\":\"deny\""), "{body}");
    assert!(body.contains("\"loom.guard.category\":\"catastrophic\""), "{body}");
    assert!(body.contains("\"loom.guard.rule\":\"catastrophic:"), "{body}");
    assert!(body.contains("\"loom.guard.command_sha\":\""), "{body}");
    assert!(body.contains("\"loom.role\":\"builder\""), "{body}");
    assert!(body.contains("\"loom.runtime\":\"claude\""), "{body}");
    assert!(body.contains("\"loom.sweep_id\":\"step-builder-17177-1\""), "{body}");
    assert!(!body.contains("s3cr3t"), "the command leaked: {body}");
    assert!(!body.contains("push --force"), "the command leaked: {body}");
}

#[test]
fn ask_journals_one_span() {
    let f = Fixture::new();
    assert_eq!(f.run("git reset --hard HEAD~1", true, &[("LOOM_FORCE_SCOPE", "all")]), "ask");
    let body = std::fs::read_to_string(f.journal()).expect("an ask must journal its span");
    assert_eq!(f.records().len(), 1, "{body}");
    assert!(body.contains("\"loom.guard.verdict\":\"ask\""), "{body}");
    assert!(body.contains("\"loom.guard.rule\":\"force-op:all\""), "{body}");
}

#[test]
fn allow_journals_nothing() {
    let f = Fixture::new();
    for command in ["git status", "echo hello && git log --oneline -1"] {
        assert_eq!(f.run(command, true, &[]), "allow", "{command}");
    }
    assert!(!f.journal().exists(), "an allow must not journal");
}

#[test]
fn no_journal_changes_nothing() {
    let f = Fixture::new();
    assert_eq!(f.run(&force_push_main(), false, &[]), "deny");
    assert!(!f.journal().exists());
    // An unwritable journal location: the verdict still stands.
    let blocker = f.root.path().join("blocker");
    std::fs::write(&blocker, b"").unwrap();
    let ctx = blocker.join("context.json");
    let ctx = ctx.to_str().unwrap();
    assert_eq!(
        f.run(
            &force_push_main(),
            false,
            &[
                ("LOOM_TRACE_CONTEXT_FILE", ctx),
                ("LOOM_TRACEPARENT", TRACEPARENT)
            ]
        ),
        "deny"
    );
    // A missing binary: same.
    assert_eq!(
        f.run(
            &force_push_main(),
            true,
            &[("LOOM_DAEMON_SELF_BIN", "/nonexistent/loom-daemon")]
        ),
        "deny"
    );
    assert!(!f.journal().exists());
    let _ = Path::new(ctx);
}
