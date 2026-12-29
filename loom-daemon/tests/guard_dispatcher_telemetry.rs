//! End-to-end: this repository's own project `PreToolUse` Bash entry.
//!
//! The path is the one a session takes: `.claude/settings.json` ->
//! `.loom/hooks/hook-wiring.sh` -> `.loom/hooks/guard-destructive.sh` ->
//! `loom-daemon guard bash`. The dispatcher runs the Rust command guard and
//! nothing else (#17242): no bash engine exists, a Repo Skills guard behind
//! `.claude/skills/repo` is never consulted, and `guards.engine: bash` /
//! `LOOM_GUARD_ENGINE=bash` select nothing. A binary that does not decide is
//! a deny through this path too, never an allow.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");
const SOURCE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
const TRACEPARENT: &str = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";

/// What a stand-in Repo Skills guard would answer for every call. The
/// dispatcher must never run it.
const STUB_REASON: &str = "linked-canonical-stub";

/// A guard that carries every marker the pre-#17242 dispatcher probed for and
/// denies every call with [`STUB_REASON`]: if the dispatcher ever consulted a
/// Repo Skills guard again, this answer is what would show.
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
    /// A git checkout carrying this repository's tracked hook surface, its
    /// real project `settings.json` and its real `.loom/config.json`, with a
    /// stub Repo Skills guard linked where the dispatcher used to look.
    fn new() -> Self {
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
        assert!(
            !dir.join(".loom/hooks/guard-destructive-generic.sh")
                .exists(),
            "no bash engine ships beside the dispatcher (#17242)"
        );
        std::fs::copy(source.join(".loom/config.json"), dir.join(".loom/config.json")).unwrap();
        std::fs::create_dir_all(dir.join(".claude/skills")).unwrap();
        std::fs::copy(source.join(".claude/settings.json"), dir.join(".claude/settings.json"))
            .unwrap();
        let skill = me.root.path().join("link-root/repo/stable/skills/repo");
        std::fs::create_dir_all(skill.join("hooks")).unwrap();
        std::fs::write(skill.join("hooks/guard-destructive.sh"), STUB_GUARD).unwrap();
        std::os::unix::fs::symlink(skill, dir.join(".claude/skills/repo")).unwrap();
        me
    }

    fn dir(&self) -> PathBuf {
        // Canonical: the guards resolve the checkout root through git.
        let base = self.root.path().canonicalize().unwrap();
        base.join("checkout")
    }

    fn journal(&self) -> PathBuf {
        self.root.path().join("trace/context.jsonl")
    }

    /// [`Checkout::project_hook_with`] with this build's daemon.
    fn project_hook(&self, command: &str, env: &[(&str, &str)]) -> (String, String) {
        self.project_hook_with(command, Some(BIN), env)
    }

    /// Run the project's first `PreToolUse` Bash hook on `command`, inside a
    /// traced execution, with `daemon` as `LOOM_DAEMON_SELF_BIN` (`None`: a
    /// path that does not exist, so the dispatcher finds no binary). Returns
    /// `(decision, reason)`.
    fn project_hook_with(
        &self,
        command: &str,
        daemon: Option<&str>,
        env: &[(&str, &str)],
    ) -> (String, String) {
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
        let mut cmd = Command::new("bash");
        cmd.args(["-c", entry])
            .current_dir(&dir)
            .env("HOME", self.root.path())
            .env("CLAUDE_PROJECT_DIR", &dir)
            .env("LOOM_TRACE_CONTEXT_FILE", self.root.path().join("trace/context.json"))
            .env("LOOM_TRACEPARENT", TRACEPARENT)
            .env("LOOM_GUARD_SHADOW_DEADLINE_MS", "500")
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_GUARD_DECISION_LOG", "0")
            .env("LOOM_ROLE", "builder")
            .env("LOOM_RUNTIME", "claude")
            .env_remove("LOOM_GUARD_ENGINE")
            .env_remove("REPO_GUARD_ENGINE")
            .env_remove("LOOM_PROJECT_ROOT")
            .env_remove("LOOM_GUARD_RUST_SHADOW")
            .env_remove("LOOM_FORCE_SCOPE")
            .env_remove("LOOM_GUARD_STASH_SCOPE")
            .env_remove("LOOM_WORKTREE_PATH")
            .env_remove("LOOM_WORKSPACE")
            .env_remove("LOOM_SWEEP_ID")
            .env_remove("LOOM_REPO")
            .env_remove("LOOM_GUARD_WIRING_FAILOPEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match daemon {
            Some(bin) => {
                cmd.env("LOOM_DAEMON_SELF_BIN", bin);
            }
            None => {
                // A self binary that does not exist: the dispatcher's lookup
                // finds no daemon.
                cmd.env("LOOM_DAEMON_SELF_BIN", self.root.path().join("absent-daemon"));
            }
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().unwrap();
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

/// The shipped default: the Rust guard decides through the project hook, its
/// denies and logged allows reach the journal, and no shadow row is written
/// beside them (nothing runs the bash engine that recorded one).
#[test]
fn the_rust_guard_decides_through_the_project_hook_and_records() {
    let c = Checkout::new();
    assert_eq!(c.project_hook("git stash pop", &[]).0, "allow");
    let (decision, reason) = c.project_hook(&format!("rm -rf {}", "/"), &[]);
    assert_eq!(decision, "deny");
    assert!(reason.contains("loom-guard rule"), "{reason}");
    let verdicts = c.spans("guard.verdict");
    let deny = verdicts
        .iter()
        .find(|v| v["loom.guard.rule"] == "catastrophic:rm-root")
        .unwrap_or_else(|| panic!("no rm-root deny record: {verdicts:?}"));
    assert_eq!(deny["loom.guard.verdict"], "deny");
    // The logged allow is recorded too when its journal append wins the race
    // with the deadline on a loaded host; whenever it lands, it is the ask.
    for v in &verdicts {
        if v["loom.guard.rule"] == "stash-scope:main-checkout" {
            assert_eq!(v["loom.guard.would"], "ask", "{v:?}");
        }
    }
    assert!(c.spans("guard.shadow").is_empty());
}

/// #17242: `guards.engine` and the two environment names select nothing. A
/// Repo Skills guard that would deny every call sits where the dispatcher
/// used to look, and is never run.
#[test]
fn no_setting_selects_a_bash_guard() {
    let c = Checkout::new();
    for env in [
        &[("LOOM_GUARD_ENGINE", "bash")][..],
        &[("REPO_GUARD_ENGINE", "bash")][..],
        &[("REPO_GUARD_ENGINE", "rust"), ("LOOM_GUARD_ENGINE", "bash")][..],
        &[("LOOM_GUARD_ENGINE", "shadow")][..],
        &[("LOOM_GUARD_ENGINE", "off")][..],
    ] {
        let (decision, reason) = c.project_hook("git stash pop", env);
        assert_eq!((decision.as_str(), reason.as_str()), ("allow", ""), "env: {env:?}");
        let (decision, reason) = c.project_hook(&format!("rm -rf {}", "/"), env);
        assert_eq!(decision, "deny", "env: {env:?}");
        assert!(reason.contains("loom-guard rule"), "env: {env:?}: {reason}");
        assert!(!reason.contains(STUB_REASON), "env: {env:?}: the linked guard answered");
    }
    std::fs::write(
        c.dir().join(".loom/config.json"),
        serde_json::to_vec(&json!({"guards": {"engine": "bash", "genericGuard": "vendored"}}))
            .unwrap(),
    )
    .unwrap();
    let (decision, reason) = c.project_hook("git stash pop", &[]);
    assert_eq!((decision.as_str(), reason.as_str()), ("allow", ""));
    let (decision, _) = c.project_hook(&format!("rm -rf {}", "/"), &[]);
    assert_eq!(decision, "deny");
}

/// A daemon that does not decide is a deny through the project hook, never an
/// allow: a missing binary, and a stub that exits 0 like a build older than
/// v0.20.192 (or one stopped by its own deadline).
#[test]
fn a_daemon_that_does_not_decide_is_a_deny_not_an_allow() {
    let c = Checkout::new();
    let old = c.root.path().join("old-daemon");
    std::fs::write(&old, "#!/usr/bin/env bash\ncat >/dev/null\nexit 0\n").unwrap();
    for daemon in [None, Some(old.to_str().unwrap())] {
        let (decision, reason) = c.project_hook_with("ls -la", daemon, &[]);
        assert_eq!(decision, "deny", "daemon: {daemon:?}: {reason}");
        assert!(reason.contains("did not decide"), "{reason}");
        assert!(reason.contains("loom-daemon-update.sh"), "{reason}");
        assert!(reason.contains("LOOM_GUARD_WIRING_FAILOPEN=1"), "{reason}");
    }
    assert!(c.spans("guard.verdict").is_empty());
    // The environment-only way out, as for a missing hook (#7761).
    let out = c.project_hook_with("ls -la", None, &[("LOOM_GUARD_WIRING_FAILOPEN", "1")]);
    assert_ne!(out.0, "deny", "{}", out.1);
}

/// The committed link itself, on a host whose link root is installed: a real
/// Repo Skills guard behind the link changes nothing. CI has only a dangling
/// link there, which the stub tests above cover.
#[test]
fn the_committed_skill_link_does_not_change_the_decision_where_it_resolves() {
    let committed = Path::new(SOURCE).join(".claude/skills/repo");
    let target =
        std::fs::read_link(&committed).expect(".claude/skills/repo is a committed symlink");
    if !committed.join("hooks/guard-destructive.sh").is_file() {
        eprintln!("not checked: {} does not resolve on this host", target.display());
        return;
    }
    let c = Checkout::new();
    std::fs::remove_file(c.dir().join(".claude/skills/repo")).unwrap();
    std::os::unix::fs::symlink(&target, c.dir().join(".claude/skills/repo")).unwrap();
    assert_eq!(
        c.project_hook("git stash pop", &[("LOOM_GUARD_ENGINE", "bash")])
            .0,
        "allow"
    );
    assert_eq!(c.project_hook(&format!("rm -rf {}", "/"), &[]).0, "deny");
}

/// The kept denies survive the deletion (#17242): what cannot be brought back
/// is denied through the dispatcher. (That configuration cannot weaken them is
/// pinned in `guard_shadow/tests.rs`.)
#[test]
fn the_kept_denies_still_deny_through_the_dispatcher() {
    let c = Checkout::new();
    let rm = ["rm", "-rf"].join(" ");
    for (command, rule) in [
        ("aws s3 rb s3://bucket-name", "catastrophic:aws-s3-rb"),
        (
            "aws s3 rm s3://bucket-name/prefix --recursive",
            "catastrophic:aws-s3-rm-recursive",
        ),
        (
            "aws cloudformation delete-stack --stack-name x",
            "catastrophic:cfn-delete-stack",
        ),
        (format!("{rm} /etc").as_str(), "rm-protected-path"),
        (format!("{rm} /opt/x").as_str(), "rm-scope-outside-repo"),
    ] {
        let (decision, reason) = c.project_hook(command, &[]);
        assert_eq!(decision, "deny", "{rule}: {reason}");
        assert!(reason.contains(rule), "{rule}: {reason}");
    }
}
