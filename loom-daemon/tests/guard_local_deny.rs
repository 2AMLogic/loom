//! `guards.denyCommands` (#18087): a repository's own deny rules in the shared
//! dispatcher, `guard-destructive.sh`.
//!
//! Every case runs the shipped hook scripts, copied into one "install" that
//! several checkouts share, against the Rust guard this crate builds. The
//! command strings are only ever hook input; nothing runs them.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");
const SOURCE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

const TARGET: &str = r#"rm -rf "$UNKNOWN_RESULTS_ROOT/sim/iq/results""#;
const CONTROLS: [&str; 4] = [
    r#"rm -rf "$OTHER_ROOT/sim/iq/results""#,
    r#"rm -f "$f""#,
    r#"rm -f "$TMPDIR/example""#,
    r#"t=$(mktemp -d); rm -rf "$t""#,
];
const EXISTING_DENY: &str = "rm -rf /etc";

/// The example rule of `defaults/docs/guard-hooks.md`.
const PATTERN: &str =
    r"(^|[;&|({[:space:]])rm[[:space:]][^;&|]*\$\{?UNKNOWN_RESULTS_ROOT([^A-Za-z0-9_]|$)";
const REASON: &str = "UNKNOWN_RESULTS_ROOT is not set here; spell the results path out.";

fn rule_config() -> Value {
    json!({"guards": {"denyCommands": [{"pattern": PATTERN, "reason": REASON}]}})
}

/// Which guard decides behind the local rules.
#[derive(Debug, Clone, Copy)]
enum Engine {
    /// The default: the Rust guard.
    Rust,
    /// `LOOM_GUARD_ENGINE=bash`.
    Bash,
    /// The default engine with no usable daemon, so the bash guard decides.
    Fallback,
}
const ENGINES: [Engine; 3] = [Engine::Rust, Engine::Bash, Engine::Fallback];

#[derive(Debug, Clone, Copy)]
enum Runtime {
    Claude,
    Codex,
    Antigravity,
    Freehand,
}
const RUNTIMES: [Runtime; 4] = [
    Runtime::Claude,
    Runtime::Codex,
    Runtime::Antigravity,
    Runtime::Freehand,
];

/// `(decision, reason)`, with `allow` for silence.
type Verdict = (String, String);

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

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

/// One installed dispatcher and the checkouts that use it.
struct Host {
    base: PathBuf,
    _tmp: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // Canonical: the guards resolve checkout roots through git.
        let base = tmp.path().canonicalize().unwrap();
        let defaults = Path::new(SOURCE).join("defaults");
        copy_tree(&defaults.join("hooks"), &base.join("install/hooks"));
        copy_tree(&defaults.join("scripts/lib"), &base.join("install/scripts/lib"));
        std::fs::create_dir_all(base.join("home")).unwrap();
        Self { base, _tmp: tmp }
    }

    /// A git checkout; `config` is its `.loom/config.json`.
    fn repo(&self, name: &str, config: &Value) -> PathBuf {
        let dir = self.base.join(name);
        std::fs::create_dir_all(dir.join(".loom")).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(".loom/config.json"), config.to_string()).unwrap();
        dir
    }

    fn command(&self, script: &str, cwd: &Path, engine: Engine) -> Command {
        let mut cmd = Command::new("bash");
        cmd.arg(self.base.join("install/hooks").join(script))
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.base.join("home"))
            .env("LOOM_DAEMON_SELF_BIN", BIN);
        match engine {
            Engine::Rust => {}
            Engine::Bash => {
                cmd.env("LOOM_GUARD_ENGINE", "bash");
            }
            Engine::Fallback => {
                cmd.env("LOOM_DAEMON_SELF_BIN", self.base.join("no-such-daemon"));
            }
        }
        cmd
    }

    /// Run the Claude Code `PreToolUse` Bash entry.
    fn claude(&self, repo: &Path, engine: Engine, command: &str) -> Verdict {
        self.ask(Runtime::Claude, repo, engine, command)
    }

    /// Put `command` to `runtime`'s entry point, in its own wire format, and
    /// read the answer back from that runtime's response format.
    fn ask(&self, runtime: Runtime, repo: &Path, engine: Engine, command: &str) -> Verdict {
        let cwd = repo.to_str().unwrap();
        let (script, event, args) = match runtime {
            Runtime::Claude => (
                "guard-destructive.sh",
                json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": cwd}),
                vec![],
            ),
            Runtime::Codex => (
                "guard-codex-bridge.sh",
                json!({"hook_event_name": "PreToolUse", "tool_name": "shell", "cwd": cwd,
                    "tool_input": {"command": ["bash", "-lc", command]}}),
                vec!["--project-root", cwd],
            ),
            Runtime::Antigravity => (
                "guard-agy-bridge.sh",
                json!({"hookEventName": "PreToolUse", "cwd": cwd, "conversationId": "c",
                    "toolCall": {"id": "t", "name": "run_command",
                        "args": {"CommandLine": command}}}),
                vec!["--project-root", cwd],
            ),
            Runtime::Freehand => (
                "guard-freehand-bridge.sh",
                json!({"event": "pre_bash", "session": "s", "cwd": cwd, "command": command}),
                vec!["--project-root", cwd],
            ),
        };
        let mut cmd = self.command(script, repo, engine);
        cmd.args(args);
        let out = run(cmd, &event.to_string());
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if matches!(runtime, Runtime::Freehand) {
            return match out.status.code() {
                Some(0) => ("allow".into(), String::new()),
                Some(1) => ("deny".into(), stderr),
                other => panic!("freehand exit {other:?}: {stderr}"),
            };
        }
        assert!(out.status.success(), "{runtime:?} {command:?}: {stderr}");
        if stdout.is_empty() {
            assert!(
                !matches!(runtime, Runtime::Antigravity),
                "Antigravity allows by saying so: {command:?}"
            );
            return ("allow".into(), String::new());
        }
        let answer: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{runtime:?} {command:?}: {e}: {stdout}"));
        let (decision, reason) = if matches!(runtime, Runtime::Antigravity) {
            (&answer["decision"], &answer["reason"])
        } else {
            let out = &answer["hookSpecificOutput"];
            assert_eq!(out["hookEventName"], "PreToolUse", "{stdout}");
            (&out["permissionDecision"], &out["permissionDecisionReason"])
        };
        (
            decision.as_str().expect("a decision").to_owned(),
            reason.as_str().unwrap_or_default().to_owned(),
        )
    }
}

fn run(mut cmd: Command, stdin: &str) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn assert_local_deny(verdict: &Verdict, context: &str) {
    assert_eq!(verdict.0, "deny", "{context}: {verdict:?}");
    assert!(verdict.1.contains(REASON), "{context}: {verdict:?}");
    assert!(verdict.1.contains("guards.denyCommands rule 1"), "{context}: {verdict:?}");
    assert!(verdict.1.contains(".loom/config.json"), "{context}: {verdict:?}");
}

/// The target is denied and every control, and an existing deny, keeps the
/// verdict the same engine gives without the rule.
#[test]
fn a_rule_denies_its_target_and_nothing_else_under_every_engine() {
    let host = Host::new();
    let plain = host.repo("plain", &json!({}));
    let ruled = host.repo("ruled", &rule_config());
    for engine in ENGINES {
        assert_local_deny(&host.claude(&ruled, engine, TARGET), &format!("{engine:?}"));
        for command in CONTROLS.into_iter().chain([EXISTING_DENY, "git status"]) {
            let baseline = host.claude(&plain, engine, command);
            let with_rule = host.claude(&ruled, engine, command);
            assert_eq!(with_rule.0, baseline.0, "{engine:?} {command}: {with_rule:?}");
            assert!(!with_rule.1.contains(REASON), "{engine:?} {command}");
        }
        assert_eq!(host.claude(&ruled, engine, EXISTING_DENY).0, "deny", "{engine:?}");
    }
    // The defaults (#17956): the Rust guard allows the target and every control
    // without the rule, and it is the Rust guard that answers.
    for command in CONTROLS.into_iter().chain([TARGET]) {
        assert_eq!(host.claude(&plain, Engine::Rust, command).0, "allow", "{command}");
    }
    for command in CONTROLS {
        assert_eq!(host.claude(&ruled, Engine::Rust, command).0, "allow", "{command}");
    }
    let deny = host.claude(&ruled, Engine::Rust, EXISTING_DENY);
    assert!(deny.1.contains("loom-guard rule"), "{deny:?}");
}

#[test]
fn every_runtime_blocks_the_target_in_its_own_format() {
    let host = Host::new();
    let plain = host.repo("plain", &json!({}));
    let ruled = host.repo("ruled", &rule_config());
    for runtime in RUNTIMES {
        let context = format!("{runtime:?}");
        assert_local_deny(&host.ask(runtime, &ruled, Engine::Rust, TARGET), &context);
        for control in CONTROLS {
            let verdict = host.ask(runtime, &ruled, Engine::Rust, control);
            assert_eq!(verdict.0, "allow", "{context} {control}: {verdict:?}");
        }
        assert_eq!(host.ask(runtime, &plain, Engine::Rust, TARGET).0, "allow", "{context}");
    }
}

#[test]
fn the_rule_is_read_from_the_main_checkout_of_a_linked_worktree() {
    let host = Host::new();
    let ruled = host.repo("ruled", &rule_config());
    git(&ruled, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let linked = host.base.join("linked");
    git(&ruled, &["worktree", "add", "-q", linked.to_str().unwrap()]);
    for engine in ENGINES {
        assert_local_deny(&host.claude(&linked, engine, TARGET), &format!("{engine:?}"));
    }
    // A worktree's own copy is agent-writable and is not read.
    let plain = host.repo("plain", &json!({}));
    git(&plain, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let other = host.base.join("other");
    git(&plain, &["worktree", "add", "-q", other.to_str().unwrap()]);
    std::fs::create_dir_all(other.join(".loom")).unwrap();
    std::fs::write(other.join(".loom/config.json"), rule_config().to_string()).unwrap();
    assert_eq!(host.claude(&other, Engine::Rust, TARGET).0, "allow");
}

#[test]
fn project_json_decides_before_config_json() {
    let host = Host::new();
    let repo = host.repo("repo", &rule_config());
    let project = repo.join(".loom-project");
    std::fs::create_dir_all(&project).unwrap();
    // Without the key, config.json still decides.
    std::fs::write(project.join("project.json"), r#"{"guards": {}}"#).unwrap();
    assert_local_deny(&host.claude(&repo, Engine::Rust, TARGET), "config.json");
    // With it, project.json does.
    std::fs::write(project.join("project.json"), r#"{"guards": {"denyCommands": []}}"#).unwrap();
    assert_eq!(host.claude(&repo, Engine::Rust, TARGET).0, "allow");
}

/// An ask stays an ask unless a local rule matches the same command.
#[test]
fn a_rule_turns_an_ask_into_a_deny_only_where_it_matches() {
    let host = Host::new();
    let mut config = rule_config();
    config["guards"]["modes"] = json!({"rm-scope-unresolved-var": "ask"});
    let repo = host.repo("repo", &config);
    assert_local_deny(&host.claude(&repo, Engine::Rust, TARGET), "rust");
    assert_eq!(host.claude(&repo, Engine::Rust, CONTROLS[0]).0, "ask");
    // The bash guard asks on a force push by default.
    let push = "git push --force origin feature/x";
    assert_eq!(host.claude(&repo, Engine::Bash, push).0, "ask");
}

#[test]
fn a_continued_line_is_joined_and_separate_lines_are_not() {
    let host = Host::new();
    let repo = host.repo("repo", &rule_config());
    let continued = "rm -rf \\\n  \"$UNKNOWN_RESULTS_ROOT/sim\"";
    assert_local_deny(&host.claude(&repo, Engine::Rust, continued), "continued");
    let separate = "rm -f \"$f\"\necho \"$UNKNOWN_RESULTS_ROOT\"";
    assert_eq!(host.claude(&repo, Engine::Rust, separate).0, "allow");
}

/// Broken rules deny every command, in the response format of the runtime,
/// with `LOOM_GUARD_WIRING_FAILOPEN=1` as the way out.
#[test]
fn rules_that_cannot_be_checked_deny_every_command() {
    let host = Host::new();
    let rule = |pattern: &str| json!({"pattern": pattern, "reason": "r"});
    let list = |rules: Value| json!({"guards": {"denyCommands": rules}}).to_string();
    let cases = [
        ("not-json", r#"{"guards": {"denyCommands": ["#.to_owned()),
        ("two-documents", format!("{} {{}}", list(json!([])))),
        ("not-a-list", list(json!("rm"))),
        ("not-an-object", list(json!(["rm"]))),
        ("no-reason", list(json!([{"pattern": "rm"}]))),
        (
            "unknown-key",
            list(json!([{"pattern": "rm", "reason": "r", "decision": "allow"}])),
        ),
        ("empty-pattern", list(json!([rule("")]))),
        ("two-line-pattern", list(json!([rule("a\nb")]))),
        ("long-pattern", list(json!([rule(&"a".repeat(513))]))),
        ("backreference", list(json!([rule(r"(a)\1")]))),
        ("bad-regex", list(json!([rule("zzz"), rule("(")]))),
        ("too-many", list(json!(vec![rule("zzz"); 33]))),
    ];
    for (name, text) in cases {
        let repo = host.repo(name, &json!({}));
        std::fs::write(repo.join(".loom/config.json"), text).unwrap();
        for engine in ENGINES {
            let verdict = host.claude(&repo, engine, "git status");
            assert_eq!(verdict.0, "deny", "{name} {engine:?}: {verdict:?}");
            assert!(verdict.1.contains("could not be checked"), "{name}: {verdict:?}");
        }
    }

    let repo = host.base.join("bad-regex");
    for runtime in RUNTIMES {
        let verdict = host.ask(runtime, &repo, Engine::Rust, "git status");
        assert_eq!(verdict.0, "deny", "{runtime:?}: {verdict:?}");
        assert!(verdict.1.contains("rule 2"), "{runtime:?}: {verdict:?}");
    }

    // The way out reaches the guard that would have decided, not an allow.
    for (command, expected) in [("git status", ""), (EXISTING_DENY, "deny")] {
        let mut cmd = host.command("guard-destructive.sh", &repo, Engine::Rust);
        cmd.env("LOOM_GUARD_WIRING_FAILOPEN", "1");
        let event = json!({"tool_name": "Bash", "tool_input": {"command": command},
            "cwd": repo.to_str().unwrap()});
        let out = run(cmd, &event.to_string());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.contains(r#""deny""#), expected == "deny", "{command}: {stdout}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("BROKEN LOCAL GUARD RULES"));
    }
}

/// No command text means no rule can match: such an event keeps the verdict it
/// has without the rule. An event that cannot be read is still denied.
#[test]
fn an_event_without_a_command_is_not_a_broken_rule() {
    let host = Host::new();
    let plain = host.repo("plain", &json!({}));
    let ruled = host.repo("ruled", &rule_config());
    let raw = |repo: &Path, engine: Engine, event: &str| {
        let out = run(host.command("guard-destructive.sh", repo, engine), event);
        assert!(out.status.success(), "{engine:?} {event}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let commandless = [
        json!({"tool_name": "Bash", "tool_input": {"command": null}}),
        json!({"tool_name": "Bash", "tool_input": {}}),
        json!({"tool_name": "Bash"}),
        json!({"tool_name": "BashOutput", "tool_input": {"bash_id": "bg1"}}),
    ];
    for engine in ENGINES {
        for mut event in commandless.clone() {
            event["cwd"] = json!(plain.to_str().unwrap());
            let baseline = raw(&plain, engine, &event.to_string());
            event["cwd"] = json!(ruled.to_str().unwrap());
            let with_rule = raw(&ruled, engine, &event.to_string());
            assert_eq!(with_rule, baseline, "{engine:?} {event}");
        }
    }
    let unreadable = [
        "",
        "not json",
        "[]",
        "{} {}",
        r#"{"tool_input": "git status"}"#,
        r#"{"tool_input": {"command": ["git", "status"]}}"#,
    ];
    for event in unreadable {
        let stdout = raw(&ruled, Engine::Rust, event);
        assert!(stdout.contains("could not be read and matched"), "{event:?}: {stdout}");
    }
}

/// A directory to put first on `PATH`, holding one stand-in program.
fn shadow_program(host: &Host, dir: &str, name: &str, body: &str) -> std::ffi::OsString {
    let dir = host.base.join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let rest = std::env::var_os("PATH").unwrap();
    std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&rest))).unwrap()
}

#[test]
fn a_failing_or_stuck_matcher_denies_within_its_bound() {
    let host = Host::new();
    let repo = host.repo("repo", &rule_config());
    let event = json!({"tool_name": "Bash", "tool_input": {"command": "git status"},
        "cwd": repo.to_str().unwrap()})
    .to_string();
    let run_with = |path: std::ffi::OsString| {
        let mut cmd = host.command("guard-destructive.sh", &repo, Engine::Rust);
        cmd.env("PATH", path);
        let out = run(cmd, &event);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let failing = shadow_program(&host, "failing", "jq", "exit 3");
    let stdout = run_with(failing);
    assert!(stdout.contains(r#""permissionDecision":"deny""#), "{stdout}");
    serde_json::from_str::<Value>(stdout.trim()).expect("the response stays JSON without jq");

    let stuck = shadow_program(&host, "stuck", "grep", "exec sleep 30");
    let start = Instant::now();
    let stdout = run_with(stuck);
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
    assert!(stdout.contains("did not finish within 5s"), "{stdout}");
}

/// The deadline covers reading the rules, not only matching them, and nothing
/// the check started outlives the hook.
#[test]
fn a_stuck_check_is_stopped_at_the_deadline_and_leaves_no_worker() {
    let host = Host::new();
    let repo = host.repo("repo", &rule_config());
    let event = json!({"tool_name": "Bash", "tool_input": {"command": "git status"},
        "cwd": repo.to_str().unwrap()})
    .to_string();
    // `jq` loads the rules; `grep` matches them.
    for program in ["jq", "grep"] {
        let pidfile = host.base.join(format!("{program}.pid"));
        let body = format!("echo $$ >'{}'\nexec sleep 30", pidfile.display());
        let mut cmd = host.command("guard-destructive.sh", &repo, Engine::Rust);
        cmd.env("PATH", shadow_program(&host, &format!("slow-{program}"), program, &body));
        let start = Instant::now();
        let out = run(cmd, &event);
        let elapsed = start.elapsed();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(elapsed < Duration::from_secs(20), "{program}: {elapsed:?}");
        assert!(stdout.contains(r#""permissionDecision":"deny""#), "{program}: {stdout}");
        assert!(stdout.contains("did not finish within 5s"), "{program}: {stdout}");

        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_owned();
        let alive = || {
            Command::new("kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        // The kill is sent before the hook returns; give the reaper a moment.
        let deadline = Instant::now() + Duration::from_secs(3);
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "{program} {pid} outlived the hook");
    }
}

/// A policy file that is there and cannot be read is not the same as no rules.
#[test]
fn an_unreadable_policy_denies_until_the_way_out_is_set() {
    let host = Host::new();
    let mode = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let denied = |repo: &Path, context: &str| {
        for engine in ENGINES {
            let verdict = host.claude(repo, engine, "git status");
            assert_eq!(verdict.0, "deny", "{context} {engine:?}: {verdict:?}");
            assert!(verdict.1.contains("cannot be read"), "{context}: {verdict:?}");
        }
    };

    let repo = host.repo("file", &rule_config());
    let config = repo.join(".loom/config.json");
    mode(&config, 0o000);
    // Root reads through any mode, so there is nothing to observe then.
    if std::fs::read(&config).is_err() {
        denied(&repo, "file");
        let mut cmd = host.command("guard-destructive.sh", &repo, Engine::Rust);
        cmd.env("LOOM_GUARD_WIRING_FAILOPEN", "1");
        let event = json!({"tool_name": "Bash", "tool_input": {"command": "git status"},
            "cwd": repo.to_str().unwrap()});
        let out = run(cmd, &event.to_string());
        assert!(!String::from_utf8_lossy(&out.stdout).contains(r#""deny""#));
        assert!(String::from_utf8_lossy(&out.stderr).contains("BROKEN LOCAL GUARD RULES"));

        mode(&config, 0o644);
        mode(&repo.join(".loom"), 0o000);
        denied(&repo, "directory");
        mode(&repo.join(".loom"), 0o755);
    }
    mode(&config, 0o644);

    let dangling = host.repo("dangling", &json!({}));
    std::fs::remove_file(dangling.join(".loom/config.json")).unwrap();
    std::os::unix::fs::symlink("no-such-file", dangling.join(".loom/config.json")).unwrap();
    denied(&dangling, "dangling link");

    let absent = host.repo("absent", &json!({}));
    std::fs::remove_file(absent.join(".loom/config.json")).unwrap();
    assert_eq!(host.claude(&absent, Engine::Rust, "git status").0, "allow");
}

#[test]
fn the_rule_is_read_from_a_checkout_whose_git_directory_is_elsewhere() {
    let host = Host::new();
    let repo = host.base.join("checkout");
    let store = host.base.join("metadata/store.git");
    std::fs::create_dir_all(repo.join(".loom")).unwrap();
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    let separate = format!("--separate-git-dir={}", store.display());
    git(&repo, &["init", "-q", "-b", "main", &separate]);
    std::fs::write(repo.join(".loom/config.json"), rule_config().to_string()).unwrap();
    // The directory holding the metadata is not the repository.
    let decoy = host.base.join("metadata/.loom");
    std::fs::create_dir_all(&decoy).unwrap();
    let other = json!({"guards": {"denyCommands": [{"pattern": "git", "reason": "decoy"}]}});
    std::fs::write(decoy.join("config.json"), other.to_string()).unwrap();

    for engine in ENGINES {
        assert_local_deny(&host.claude(&repo, engine, TARGET), &format!("{engine:?}"));
    }
    let status = host.claude(&repo, Engine::Rust, "git status");
    assert_eq!(status.0, "allow", "{status:?}");
}

/// The deadline is running at the first access to a policy file, with or without
/// rules in it, and a read that fails part way is not a complete policy.
#[test]
fn the_first_read_of_a_policy_is_bounded_and_must_complete() {
    let host = Host::new();
    let ruled = host.repo("ruled", &rule_config());
    let plain = host.repo("plain", &json!({}));
    // Only the policy read passes `cat` a path; the hook event comes on stdin.
    let cases = [
        ("stuck", "exec sleep 30", "did not finish within 5s"),
        ("partial", "printf '{'; exit 1", "cannot be read"),
    ];
    for (name, failure, expected) in cases {
        let body = format!("case \"$*\" in *config.json) {failure} ;; esac\nexec /bin/cat \"$@\"");
        let path = shadow_program(&host, name, "cat", &body);
        for repo in [&ruled, &plain] {
            let mut cmd = host.command("guard-destructive.sh", repo, Engine::Rust);
            cmd.env("PATH", &path);
            let event = json!({"tool_name": "Bash", "tool_input": {"command": "git status"},
                "cwd": repo.to_str().unwrap()});
            let start = Instant::now();
            let out = run(cmd, &event.to_string());
            assert!(start.elapsed() < Duration::from_secs(20), "{name}: {:?}", start.elapsed());
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains(r#""permissionDecision":"deny""#), "{name}: {stdout}");
            assert!(stdout.contains(expected), "{name}: {stdout}");
        }
    }
}

/// With `xpg_echo`, `echo` would turn the response's JSON escapes into bytes.
#[test]
fn a_multiline_reason_survives_xpg_echo() {
    let host = Host::new();
    let reason = "first line\nsecond \"quoted\" \\ line";
    let config = json!({"guards": {"denyCommands": [{"pattern": "status", "reason": reason}]}});
    let repo = host.repo("repo", &config);
    let mut cmd = host.command("guard-destructive.sh", &repo, Engine::Rust);
    cmd.env("BASHOPTS", "xpg_echo");
    let event = json!({"tool_name": "Bash", "tool_input": {"command": "git status"},
        "cwd": repo.to_str().unwrap()});
    let out = run(cmd, &event.to_string());
    let answer: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let got = answer["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(got.contains(reason), "{got:?}");
}

/// The timer's `sleep` is waited for by the hook, not left to an orphan reaper.
/// The check runs in a child of the test binary that becomes a subreaper, so one
/// left behind lands there. The setting is process-wide: in the shared test
/// runner it would also adopt, and never reap, the other tests' killed workers.
#[cfg(target_os = "linux")]
#[test]
fn the_deadline_timer_is_reaped_by_the_hook() {
    const CHILD_ENV: &str = "LOOM_TEST_SUBREAPER_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "the_deadline_timer_is_reaped_by_the_hook",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stdout}\n{stderr}");
        // A filter that matches no test also exits zero.
        assert!(stdout.contains("test result: ok. 1 passed"), "{stdout}");
        return;
    }
    // SAFETY: prctl with this option takes plain integers.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let host = Host::new();
    let repo = host.repo("repo", &rule_config());
    let pidfile = host.base.join("timer.pid");
    let file = pidfile.display();
    // Record the timer's `sleep`, and hold the decision until it has started.
    let sleep = format!("[ \"$1\" = 5 ] && echo $$ >'{file}'\nexec /bin/sleep \"$@\"");
    shadow_program(&host, "reap", "sleep", &sleep);
    let grep = format!("until [ -s '{file}' ]; do /bin/sleep 0.01; done\nexec /bin/grep \"$@\"");
    let path = shadow_program(&host, "reap", "grep", &grep);
    for (command, denied) in [("git status", false), (TARGET, true)] {
        let _ = std::fs::remove_file(&pidfile);
        let mut cmd = host.command("guard-destructive.sh", &repo, Engine::Rust);
        cmd.env("PATH", &path);
        let event = json!({"tool_name": "Bash", "tool_input": {"command": command},
            "cwd": repo.to_str().unwrap()});
        let out = run(cmd, &event.to_string());
        assert_eq!(String::from_utf8_lossy(&out.stdout).contains(r#""deny""#), denied);
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: a null status pointer is allowed.
        let left = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(left, -1, "{command}: the timer's sleep {pid} was left behind");
    }
}
