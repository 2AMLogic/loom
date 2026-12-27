//! End-to-end: this repository's own project `PreToolUse` Bash entry, with a
//! Repo Skills guard reachable through `.claude/skills/repo` (#17633).
//!
//! `guard_verdict_hook.rs` and `guard_shadow_hook.rs` run
//! `guard-destructive-generic.sh` directly, so they cannot see a change in
//! WHICH guard the dispatcher runs. Here the path is the one a session takes:
//! `.claude/settings.json` -> `.loom/hooks/hook-wiring.sh` ->
//! `.loom/hooks/guard-destructive.sh` -> an engine, in a checkout whose
//! `.claude/skills/repo` is a symlink to a guard that passes every dispatcher
//! probe and records nothing. With this repository's own `.loom/config.json`
//! (`guards.genericGuard: "vendored"`) the vendored engine must still answer
//! and both `guard.verdict` and `guard.shadow` must reach the trace journal
//! when a bash guard decides; without that key the linked guard answers. Those
//! tests select the bash guard; the last one runs the default, the Rust guard
//! (#17242).

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");
const SOURCE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
const TRACEPARENT: &str = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";
/// What the stand-in Repo Skills guard answers, for every call.
const STUB_REASON: &str = "linked-canonical-stub";

/// A guard that carries every dispatcher marker, denies every call with
/// [`STUB_REASON`] and records no telemetry: Repo Skills 0.29.61 in the two
/// respects this test is about.
const STUB_GUARD: &str = r#"#!/usr/bin/env bash
# repo#29  worktree-write-confinement  --comment|--search  --arg|--argjson
# gh-comment-body-literal-at
cat >/dev/null
printf '%s\n' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"linked-canonical-stub"}}'
"#;

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if std::fs::metadata(&src).unwrap().is_dir() {
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

struct Checkout {
    root: tempfile::TempDir,
}

impl Checkout {
    /// A git checkout carrying this repository's tracked hook surface, its real
    /// project `settings.json` and its real `.loom/config.json`. `link` is
    /// where `.claude/skills/repo` points; `pinned: false` drops
    /// `guards.genericGuard` from the config, as in a repository that never
    /// set it.
    fn new(pinned: bool, link: Option<&Path>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let me = Self { root };
        let dir = me.dir();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&dir)
            .status()
            .unwrap()
            .success());
        let source = Path::new(SOURCE);
        // The tracked mirror the project hook runs, and the libraries it sources.
        copy_tree(&source.join(".loom/hooks"), &dir.join(".loom/hooks"));
        copy_tree(&source.join("defaults/scripts/lib"), &dir.join(".loom/scripts/lib"));
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(source.join(".loom/config.json")).unwrap())
                .unwrap();
        assert_eq!(
            config["guards"]["genericGuard"], "vendored",
            ".loom/config.json no longer pins the vendored guard (#17633)"
        );
        if !pinned {
            config["guards"]
                .as_object_mut()
                .unwrap()
                .remove("genericGuard");
        }
        std::fs::write(
            dir.join(".loom/config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join(".claude/skills")).unwrap();
        std::fs::copy(source.join(".claude/settings.json"), dir.join(".claude/settings.json"))
            .unwrap();
        let target = link.map_or_else(|| me.stub_payload(), Path::to_path_buf);
        std::os::unix::fs::symlink(target, dir.join(".claude/skills/repo")).unwrap();
        me
    }

    fn dir(&self) -> PathBuf {
        // Canonical: the guards resolve the checkout root through git.
        let base = self.root.path().canonicalize().unwrap();
        base.join("checkout")
    }

    /// `<link root>/repo/stable/skills/repo`, holding only the stub guard.
    fn stub_payload(&self) -> PathBuf {
        let skill = self.root.path().join("link-root/repo/stable/skills/repo");
        std::fs::create_dir_all(skill.join("hooks")).unwrap();
        std::fs::write(skill.join("hooks/guard-destructive.sh"), STUB_GUARD).unwrap();
        skill
    }

    fn journal(&self) -> PathBuf {
        self.root.path().join("trace/context.jsonl")
    }

    /// Run the project's first `PreToolUse` Bash hook on `command`, inside a
    /// traced execution. Returns `(decision, reason)`.
    fn project_hook(&self, command: &str) -> (String, String) {
        self.project_hook_with(command, "bash")
    }

    /// [`Checkout::project_hook`] with `engine` as `LOOM_GUARD_ENGINE`; empty
    /// is the shipped default (#17242).
    fn project_hook_with(&self, command: &str, engine: &str) -> (String, String) {
        let dir = self.dir();
        let settings: Value =
            serde_json::from_slice(&std::fs::read(dir.join(".claude/settings.json")).unwrap())
                .unwrap();
        let entry = settings["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["matcher"] == "Bash")
            .and_then(|m| m["hooks"][0]["command"].as_str())
            .expect("a PreToolUse Bash hook in .claude/settings.json");
        assert!(entry.contains("guard-destructive.sh"), "first Bash hook: {entry}");
        std::fs::create_dir_all(self.root.path().join("trace")).unwrap();
        let mut child = Command::new("bash")
            .args(["-c", entry])
            .current_dir(&dir)
            .env("HOME", self.root.path())
            .env("CLAUDE_PROJECT_DIR", &dir)
            .env("LOOM_DAEMON_SELF_BIN", BIN)
            .env("LOOM_TRACE_CONTEXT_FILE", self.root.path().join("trace/context.json"))
            .env("LOOM_TRACEPARENT", TRACEPARENT)
            .env("LOOM_GUARD_SHADOW_DEADLINE_MS", "500")
            .env("LOOM_GUARD_ENGINE", engine)
            .env_remove("REPO_GUARD_ENGINE")
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_GUARD_DECISION_LOG", "0")
            .env("LOOM_ROLE", "builder")
            .env("LOOM_RUNTIME", "claude")
            .env_remove("LOOM_PROJECT_ROOT")
            .env_remove("LOOM_GUARD_RUST_SHADOW")
            .env_remove("LOOM_FORCE_SCOPE")
            .env_remove("LOOM_GUARD_STASH_SCOPE")
            .env_remove("LOOM_WORKTREE_PATH")
            .env_remove("LOOM_WORKSPACE")
            .env_remove("LOOM_SWEEP_ID")
            .env_remove("LOOM_REPO")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": dir})
            .to_string();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "hook exit: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.trim().is_empty() {
            return ("allow".into(), String::new());
        }
        let v: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("hook output is not one JSON object ({e}): {stdout}"));
        let field = |k: &str| {
            v["hookSpecificOutput"][k]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        (field("permissionDecision"), field("permissionDecisionReason"))
    }

    /// The journal's records for span `name`, as their attribute maps.
    fn spans(&self, name: &str) -> Vec<serde_json::Map<String, Value>> {
        fn attrs(v: &Value) -> Option<&serde_json::Map<String, Value>> {
            match v {
                Value::Object(m) => match m.get("attributes") {
                    Some(Value::Object(a)) if a.contains_key("loom.guard.verdict") => Some(a),
                    _ => m.values().find_map(attrs),
                },
                Value::Array(a) => a.iter().find_map(attrs),
                _ => None,
            }
        }
        let needle = format!("\"{name}\"");
        std::fs::read_to_string(self.journal())
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&needle))
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|v| {
                attrs(&v)
                    .unwrap_or_else(|| panic!("no attributes in {v}"))
                    .clone()
            })
            .collect()
    }
}

fn assert_vendored_ask_with_both_records(c: &Checkout) {
    let (decision, reason) = c.project_hook("git stash pop");
    assert_eq!(decision, "ask", "reason: {reason}");
    assert!(!reason.contains(STUB_REASON), "the linked guard answered: {reason}");
    let verdicts = c.spans("guard.verdict");
    assert_eq!(verdicts.len(), 1, "guard.verdict records: {verdicts:?}");
    assert_eq!(verdicts[0]["loom.guard.verdict"], "ask");
    assert_eq!(verdicts[0]["loom.guard.rule"], "stash-scope:main-checkout");
    let shadows = c.spans("guard.shadow");
    assert_eq!(shadows.len(), 1, "guard.shadow records: {shadows:?}");
    assert_eq!(shadows[0]["loom.guard.bash_verdict"], "ask");
    assert_eq!(shadows[0]["loom.guard.bash_rule"], "stash-scope:main-checkout");
    assert_eq!(shadows[0]["loom.guard.command_sha"], verdicts[0]["loom.guard.command_sha"]);
}

#[test]
fn this_repository_with_the_skill_link_resolved_keeps_the_decision_and_both_records() {
    let c = Checkout::new(true, None);
    assert!(c
        .dir()
        .join(".claude/skills/repo/hooks/guard-destructive.sh")
        .is_file());
    assert_vendored_ask_with_both_records(&c);
}

/// The control that makes the test above mean something: the same checkout
/// without the key hands the call to the linked guard, so the link does
/// resolve and does pass every dispatcher probe, and guard selection in a
/// repository that never set the key is what it was.
#[test]
fn a_repository_without_the_key_still_runs_the_linked_guard() {
    let c = Checkout::new(false, None);
    let (decision, reason) = c.project_hook("git stash pop");
    assert_eq!((decision.as_str(), reason.as_str()), ("deny", STUB_REASON));
}

/// A pinned repository that lost its vendored engine is not left without a guard.
#[test]
fn a_pinned_repository_without_the_vendored_engine_falls_back_to_the_linked_guard() {
    let c = Checkout::new(true, None);
    std::fs::remove_file(c.dir().join(".loom/hooks/guard-destructive-generic.sh")).unwrap();
    let (decision, reason) = c.project_hook("git stash pop");
    assert_eq!((decision.as_str(), reason.as_str()), ("deny", STUB_REASON));
}

/// The shipped default (#17242): the Rust guard decides, ahead of either bash
/// guard, and its denies and logged allows reach the journal.
#[test]
fn by_default_the_rust_guard_decides_and_records() {
    for pinned in [true, false] {
        let c = Checkout::new(pinned, None);
        assert_eq!(c.project_hook_with("git stash pop", "").0, "allow");
        let (decision, reason) = c.project_hook_with(&format!("rm -rf {}", "/"), "");
        assert_eq!(decision, "deny");
        assert!(reason.contains("loom-guard rule"), "{reason}");
        let verdicts = c.spans("guard.verdict");
        assert_eq!(verdicts.len(), 2, "{verdicts:?}");
        assert_eq!(verdicts[0]["loom.guard.would"], "ask");
        assert_eq!(verdicts[1]["loom.guard.rule"], "catastrophic:rm-root");
        assert!(c.spans("guard.shadow").is_empty());
    }
}

/// The committed link itself, on a host whose link root is installed. A host
/// without it (CI) has only a dangling link, where the dispatcher has always
/// run the vendored engine; the stub tests above cover the resolved case there.
#[test]
fn the_committed_skill_link_keeps_the_decision_and_both_records_where_it_resolves() {
    let committed = Path::new(SOURCE).join(".claude/skills/repo");
    let target =
        std::fs::read_link(&committed).expect(".claude/skills/repo is a committed symlink");
    if !committed.join("hooks/guard-destructive.sh").is_file() {
        eprintln!("not checked: {} does not resolve on this host", target.display());
        return;
    }
    assert_vendored_ask_with_both_records(&Checkout::new(true, Some(&target)));
}
