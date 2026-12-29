//! End-to-end (#16718): `loom-daemon scratch dir`, the Cargo target-dir hook
//! and the rm-scope deletion hook, **together** — the three checks that
//! `cargo_target_guard_hook.rs` (Cargo) covers on its own; the deletion
//! half is the Rust command guard's rm scope, run through its dispatcher.
//!
//! What is pinned is the agreement between them: a directory the helper
//! prints is one the Cargo hook lets a real build into and the deletion hook
//! lets the same session remove, under the default root and under a configured
//! one; a sibling in the same session dir survives that removal; and none of
//! it widens anything — a peer session is still refused the deletion, and an
//! unmarked directory under the scratch root is still refused the build.
//!
//! The session identity reaches each hook the way it does in production: on
//! the hook's **stdin**, written here by the test the way the harness writes
//! it. The helper alone reads `CLAUDE_CODE_SESSION_ID` from its environment,
//! which is the shape a Claude Code Bash tool call gives it.
//!
//! FIXTURE LOCATION MATTERS (the bash suite's rule): everything lives under
//! the real `$HOME`, never under `$TMPDIR`. `/tmp/*`, `/var/tmp/*` and
//! `/var/folders/*` are on the rm-scope ephemeral allowlist, so a fixture there
//! would be admitted by that allowlist before the carve-out is consulted and
//! every refusal below would pass vacuously.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use loom_daemon::disk_headroom::path_free_gb;
use serde_json::{json, Value};

mod common;

const DAEMON: &str = env!("CARGO_BIN_EXE_loom-daemon");
const WORKFLOW_HOOK: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks/guard-loom-workflow.sh");
/// The dispatcher, which runs the Rust command guard's rm scope (#17242).
const DESTRUCTIVE_HOOK: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks/guard-destructive.sh");
const MARKER: &str = ".loom-session-scratch";
const SID: &str = "aaaaaaaa-1111-2222-3333-444444444444";
const PEER: &str = "bbbbbbbb-5555-6666-7777-888888888888";

/// Every ambient variable that could decide a guard verdict, so the fixtures
/// below are the only input (the bash harness's hermetic unset list, plus the
/// two this feature adds).
const HERMETIC_UNSET: &[&str] = &[
    "LOOM_FORCE_SCOPE",
    "LOOM_DEFAULT_BRANCH",
    "LOOM_GUARD_SQL",
    "LOOM_GUARD_CLOUD",
    "LOOM_GUARD_REVERSIBLE_GH",
    "LOOM_RM_SCOPE",
    "LOOM_GUARD_READONLY_FASTPATH",
    "LOOM_GUARD_WORKTREE_ISOLATION",
    "LOOM_WORKTREE_PATH",
    "LOOM_WORKTREE_ROOT",
    "LOOM_WORKSPACE",
    "LOOM_GUARD_DECISION_LOG",
    "LOOM_GUARD_DECISION_LOG_FILE",
    "LOOM_GUARD_STASH_SCOPE",
    "LOOM_ROLE",
    "LOOM_GUARD_CARGO_CLEAN",
    "LOOM_GUARD_CARGO_TARGET_DIR",
    "LOOM_GUARD_CARGO_SHARED_TARGET",
    "LOOM_GUARD_SESSION_ID",
    "LOOM_GUARD_SCRATCH_ROOT",
    "LOOM_SWEEP_ID",
    "CARGO_TARGET_DIR",
    "CARGO_HOME",
    "CARGO_BUILD_TARGET_DIR",
    "LOOM_WORKTREE_CARGO_TARGET_DIR",
    "LOOM_TRACEPARENT",
    "LOOM_TRACE_CONTEXT_FILE",
];

struct Fixture {
    root: tempfile::TempDir,
    /// Working directory, initialized as a Git checkout by `new`.
    repo: PathBuf,
    /// A private `$HOME` for every child process; the default scratch root
    /// lives under it, so the real one is never touched.
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self::plain();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .arg(&fixture.repo)
            .status()
            .unwrap()
            .success());
        fixture
    }

    fn plain() -> Self {
        let real_home = dirs::home_dir().expect("a home directory");
        let root = tempfile::Builder::new()
            .prefix(".loom-session-scratch-e2e-")
            .tempdir_in(&real_home)
            .unwrap();
        let repo = root.path().join("repo");
        let home = root.path().join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(root.path().join("tmpdir")).unwrap();
        Self { root, repo, home }
    }

    /// The scratch root the hooks and helper are pointed at, when not the default.
    fn external_root(&self) -> PathBuf {
        self.root.path().join("ext/scratch")
    }

    /// A child process with the hermetic baseline and this fixture's HOME.
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("TMPDIR", self.root.path().join("tmpdir"))
            .env("LOOM_CONFIG_DEFAULTS_FILE", self.root.path().join("defaults.json"))
            .env("LOOM_GUARD_DECISION_LOG", "0")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("LOOM_DAEMON_SELF_BIN")
            .env_remove("CLAUDE_CODE_SESSION_ID");
        for key in HERMETIC_UNSET {
            cmd.env_remove(key);
        }
        cmd
    }

    fn output(cmd: &mut Command) -> Output {
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    /// `loom-daemon scratch dir <name>`, as an agent's Bash tool call runs it.
    fn scratch_dir(&self, session: Option<&str>, root: Option<&Path>, name: &str) -> Output {
        let mut cmd = self.command(DAEMON);
        cmd.args(["scratch", "dir", name]);
        if let Some(s) = session {
            cmd.env("CLAUDE_CODE_SESSION_ID", s);
        }
        if let Some(r) = root {
            cmd.env("LOOM_GUARD_SCRATCH_ROOT", r);
        }
        Self::output(&mut cmd)
    }

    /// The one success shape: exit 0 and exactly one absolute line.
    fn scratch_dir_ok(&self, session: &str, root: Option<&Path>, name: &str) -> PathBuf {
        let out = self.scratch_dir(Some(session), root, name);
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.lines().count(), 1, "exactly one line: {text:?}");
        let path = PathBuf::from(text.trim_end_matches('\n'));
        assert!(path.is_absolute() && path.is_dir(), "{}", path.display());
        path
    }

    /// Run `hook` with `session` as the `session_id` on its stdin; (decision, reason).
    fn hook(
        &self,
        hook: &str,
        command: &str,
        session: Option<&str>,
        root: Option<&Path>,
        cwd: &Path,
    ) -> (String, String) {
        let mut input =
            json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": cwd});
        if let Some(s) = session {
            input["session_id"] = Value::from(s);
        }
        let text = self.feed(hook, input, root);
        if text.trim().is_empty() {
            return ("allow".into(), String::new());
        }
        let v: Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("malformed {text}: {e}"));
        let h = &v["hookSpecificOutput"];
        (
            h["permissionDecision"].as_str().unwrap().into(),
            h["permissionDecisionReason"].as_str().unwrap_or("").into(),
        )
    }

    /// One hook invocation over `input` on stdin; its stdout.
    fn feed(&self, hook: &str, input: Value, root: Option<&Path>) -> String {
        let mut cmd = self.command("bash");
        cmd.arg(hook)
            .env("LOOM_DAEMON_SELF_BIN", DAEMON)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(r) = root {
            cmd.env("LOOM_GUARD_SCRATCH_ROOT", r);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "hook must exit 0: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn cargo_hook(
        &self,
        command: &str,
        session: Option<&str>,
        root: Option<&Path>,
    ) -> (String, String) {
        self.hook(WORKFLOW_HOOK, command, session, root, &self.repo)
    }

    fn rm_hook(
        &self,
        command: &str,
        session: Option<&str>,
        root: Option<&Path>,
    ) -> (String, String) {
        self.hook(DESTRUCTIVE_HOOK, command, session, root, &self.repo)
    }

    /// A dep-less crate; `cargo build` into `target` must produce its binary.
    fn build_hello_into(&self, target: &Path) {
        let crate_dir = self.root.path().join("hello");
        std::fs::create_dir_all(crate_dir.join("src")).unwrap();
        std::fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"hello\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(crate_dir.join("src/main.rs"), "fn main() { println!(\"hello\"); }\n")
            .unwrap();
        let mut cmd = self.command(env!("CARGO"));
        cmd.current_dir(&crate_dir)
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_HOME", self.root.path().join("cargo-home"))
            .args(["build", "--offline"]);
        let out = Self::output(&mut cmd);
        assert!(out.status.success(), "cargo build: {}", String::from_utf8_lossy(&out.stderr));
        assert!(target.join("debug/hello").is_file(), "the build used the scratch dir");
    }
}

/// Whether the Cargo guard has a say for this scratch root. It denies only
/// targets under `/tmp`, `$TMPDIR`, `~`, `~/.cache` or `.loom/target-*`, so
/// only a root beneath one of them — the default, `~/.cache/loom/…` — needs
/// the session-scratch admit; the fixture's external root is outside them all.
fn cargo_guard_judges(scratch_root: &Path, home: &Path) -> bool {
    scratch_root.starts_with(home)
}

/// The whole chain under one root: the default, or an external one.
fn exercise_chain(f: &Fixture, root: Option<&Path>, scratch_root: &Path) {
    // 1. The helper creates the dir and names it literally.
    let child = f.scratch_dir_ok(SID, root, "cargo-target");
    let session_dir = scratch_root.join(SID);
    assert_eq!(child, session_dir.join("cargo-target"));
    assert_eq!(
        std::fs::read_to_string(session_dir.join(MARKER)).unwrap(),
        format!("session={SID}\n")
    );
    let literal = child.display().to_string();

    // 2. A real build can use it.
    f.build_hello_into(&child);

    // 3. The Cargo hook admits the build for this session. Under the default
    //    root (beneath `~/.cache`, a forbidden root) that admission is the
    //    session-scratch one, so nobody else gets it; under an external root
    //    the Cargo guard never denied a build, for anyone — the deletion hook
    //    below is the gate there.
    let build = format!("CARGO_TARGET_DIR='{literal}' cargo build");
    assert_eq!(f.cargo_hook(&build, Some(SID), root).0, "allow");
    for other in [None, Some(PEER)] {
        let (decision, reason) = f.cargo_hook(&build, other, root);
        if cargo_guard_judges(scratch_root, &f.home) {
            assert_eq!(decision, "deny", "session {other:?}: {reason}");
            assert!(reason.starts_with("BLOCKED [cargo-target-dir]"), "{reason}");
            assert!(reason.contains("session-scratch root"), "{reason}");
        } else {
            assert_eq!((decision.as_str(), reason.as_str()), ("allow", ""), "session {other:?}");
        }
    }

    // 4. A sibling in the same session dir; then THIS session removes the
    //    build dir by its printed literal path, and only it.
    let sibling = f.scratch_dir_ok(SID, root, "sibling");
    std::fs::write(sibling.join("kept"), "x").unwrap();
    let rm = format!("rm -rf '{literal}'");
    for other in [None, Some(PEER)] {
        let (decision, reason) = f.rm_hook(&rm, other, root);
        assert_eq!(decision, "deny", "session {other:?}: {reason}");
    }
    let (decision, reason) = f.rm_hook(&rm, Some(SID), root);
    assert_eq!(decision, "allow", "{reason}");
    std::fs::remove_dir_all(&child).unwrap();
    assert!(!child.exists());
    assert!(sibling.join("kept").is_file(), "the sibling survived the cleanup");

    // 5. The whole session dir is removable too — by its owner only. The
    //    root itself never is.
    let rm_all = format!("rm -rf '{}'", session_dir.display());
    assert_eq!(f.rm_hook(&rm_all, Some(PEER), root).0, "deny");
    let (decision, reason) = f.rm_hook(&rm_all, Some(SID), root);
    assert_eq!(decision, "allow", "{reason}");
    assert_eq!(
        f.rm_hook(&format!("rm -rf '{}'", scratch_root.display()), Some(SID), root)
            .0,
        "deny",
        "never the root"
    );
}

#[test]
fn chain_under_the_default_root() {
    let f = Fixture::new();
    exercise_chain(&f, None, &f.home.join(".cache/loom/session-scratch"));
}

#[test]
fn chain_under_an_env_root() {
    let f = Fixture::new();
    let root = f.external_root().join("Build Volume");
    exercise_chain(&f, Some(&root), &root);

    // One root, everywhere: with the root moved to the env value, the default
    // location is no longer session-owned, marker or not — the Cargo hook and
    // the deletion hook agree on that.
    let old = f.home.join(".cache/loom/session-scratch").join(SID);
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(MARKER), format!("session={SID}\n")).unwrap();
    let build = format!("CARGO_TARGET_DIR={}/cargo-target cargo build", old.display());
    let (decision, reason) = f.cargo_hook(&build, Some(SID), Some(&root));
    assert_eq!(decision, "deny", "{reason}");
    assert!(reason.contains("which is under ~/.cache."), "{reason}");
    assert_eq!(
        f.rm_hook(&format!("rm -rf {}", old.display()), Some(SID), Some(&root))
            .0,
        "deny"
    );
}

#[test]
fn chain_under_a_config_tier_root() {
    let f = Fixture::new();
    let root = f.external_root();
    std::fs::create_dir_all(f.repo.join(".loom")).unwrap();
    std::fs::write(
        f.repo.join(".loom/config.json"),
        format!(r#"{{"guards":{{"scratchRoot":"{}"}}}}"#, root.display()),
    )
    .unwrap();
    // Neither the helper nor the hooks are told the root by env: all three
    // read the same tier file.
    exercise_chain(&f, None, &root);
}

#[test]
fn cargo_hook_agrees_with_helper_from_a_symlinked_or_relative_subdirectory() {
    let f = Fixture::new();
    // Inside ~/.cache so that a build needs the session's ownership proof.
    let root = f.home.join(".cache/configured-volume");
    std::fs::create_dir(f.repo.join(".loom")).unwrap();
    let config = json!({"guards": {"scratchRoot": root}});
    std::fs::write(f.repo.join(".loom/config.json"), config.to_string()).unwrap();
    let src = f.repo.join("src");
    let alias = f.root.path().join("src-link");
    std::fs::create_dir(&src).unwrap();
    std::os::unix::fs::symlink(&src, &alias).unwrap();

    // Both commands run inside src/. Pass each spelling explicitly, just
    // as the hook forwards its input cwd to the guard CLI.
    let f = Fixture { repo: src, ..f };
    for cwd in [alias.as_path(), Path::new(".")] {
        let out = Fixture::output(
            f.command(DAEMON)
                .args(["scratch", "dir", "cargo-target", "--cwd"])
                .arg(cwd)
                .env("CLAUDE_CODE_SESSION_ID", SID),
        );
        assert!(out.status.success(), "{cwd:?}: {}", String::from_utf8_lossy(&out.stderr));
        let child = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim_end());
        assert_eq!(child, root.join(SID).join("cargo-target"));
        let build = format!("cargo build --target-dir {}", child.display());
        for (session, expected) in [(SID, "allow"), (PEER, "deny")] {
            let (decision, reason) = f.hook(WORKFLOW_HOOK, &build, Some(session), None, cwd);
            assert_eq!(decision, expected, "{cwd:?}: {reason}");
        }
    }
}

#[test]
fn guards_status_names_the_tracked_tier_that_supplied_the_scratch_root() {
    for (value, rejected) in [(json!("/volumes/build/scratch"), false), (json!(42), true)] {
        let f = Fixture::new();
        let machine = json!({"guards": {"scratchRoot": f.external_root()}});
        std::fs::write(f.root.path().join("defaults.json"), machine.to_string()).unwrap();
        let git = |args: &[&str]| common::git(&f.repo, args);
        git(&["commit", "--allow-empty", "-qm", "before repo config"]);
        std::fs::create_dir(f.repo.join(".loom")).unwrap();
        let config = json!({"guards": {"scratchRoot": value}});
        std::fs::write(f.repo.join(".loom/config.json"), config.to_string()).unwrap();
        git(&["add", ".loom/config.json"]);
        git(&["commit", "-qm", "set scratch root"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        git(&["checkout", "-q", "--detach", "HEAD^"]);

        let out = Fixture::output(f.command(DAEMON).args(["guards", "status", "--json"]));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let scratch = &report["scratch"];
        assert_eq!(scratch["origin"], ".loom/config.json");
        assert_eq!(scratch["rejected"].is_string(), rejected);
        if !rejected {
            assert_eq!(scratch["root"], value);
        }
    }
}

#[test]
fn machine_scratch_config_applies_only_inside_a_git_worktree() {
    for (f, in_git) in [(Fixture::new(), true), (Fixture::plain(), false)] {
        let configured = f.external_root();
        let default = f.home.join(".cache/loom/session-scratch");
        let env_root = f.home.join(".cache/overridden");
        let config = json!({"guards": {"scratchRoot": configured}});
        std::fs::write(f.root.path().join("defaults.json"), config.to_string()).unwrap();
        let (root, source) = if in_git {
            (&configured, "config")
        } else {
            (&default, "default")
        };
        for (override_root, expected, source) in [
            (None, root, source),
            (Some(env_root.as_path()), &env_root, "env"),
        ] {
            let child = f.scratch_dir_ok(SID, override_root, "cargo-target");
            assert_eq!(child, expected.join(SID).join("cargo-target"));

            let mut status = f.command(DAEMON);
            status.args(["guards", "status", "--json"]);
            if let Some(dir) = override_root {
                status.env("LOOM_GUARD_SCRATCH_ROOT", dir);
            }
            let out = Fixture::output(&mut status);
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report["scratch"]["root"], json!(expected));
            assert_eq!(report["scratch"]["source"], source);

            let build = format!("CARGO_TARGET_DIR={} cargo build", child.display());
            assert_eq!(f.cargo_hook(&build, Some(SID), override_root).0, "allow");
            let cleanup = format!("rm -rf {}", child.display());
            assert_eq!(f.rm_hook(&cleanup, Some(SID), override_root).0, "allow");
            assert_eq!(f.rm_hook(&cleanup, Some(PEER), override_root).0, "deny");
        }
    }
}

#[test]
fn guards_status_screens_the_same_root_for_every_repo_spelling() {
    let f = Fixture::new();
    let nested = f.repo.join("src");
    let alias = f.root.path().join("repo-link");
    std::fs::create_dir(&nested).unwrap();
    std::os::unix::fs::symlink(&f.repo, &alias).unwrap();
    std::fs::create_dir(f.repo.join(".loom")).unwrap();

    for (root, rejected) in [
        (f.repo.canonicalize().unwrap(), true),
        (f.external_root(), false),
    ] {
        let config = json!({"guards": {"scratchRoot": root}});
        std::fs::write(f.repo.join(".loom/config.json"), config.to_string()).unwrap();
        for (cwd, arg) in [
            (&f.repo, None),
            (&f.repo, Some(f.repo.as_path())),
            (&f.repo, Some(Path::new("."))),
            (&nested, Some(Path::new(".."))),
            (&nested, Some(alias.as_path())),
        ] {
            let mut cmd = f.command(DAEMON);
            cmd.current_dir(cwd).args(["guards", "status", "--json"]);
            if let Some(arg) = arg {
                cmd.arg("--repo").arg(arg);
            }
            let out = Fixture::output(&mut cmd);
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            let scratch = &report["scratch"];
            assert_eq!(scratch["source"], "config");
            assert_eq!(scratch["rejected"].is_string(), rejected, "{arg:?}: {scratch}");
            let warned = report["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["headline"] == "SCRATCH-ROOT-REJECTED");
            assert_eq!(warned, rejected, "{arg:?}: {scratch}");
            if !rejected {
                assert_eq!(scratch["root"], json!(root));
            }
        }
    }
}

#[test]
fn unowned_targets_under_the_scratch_root_are_still_refused() {
    let f = Fixture::new();
    let root = f.home.join(".cache/loom/session-scratch");
    // A hand-made dir with no marker: the Cargo hook refuses it even with a
    // session id, and so does the deletion hook.
    let unmarked = root.join(SID).join("hand-made");
    std::fs::create_dir_all(&unmarked).unwrap();
    let build = format!("CARGO_TARGET_DIR={} cargo build", unmarked.display());
    let (decision, reason) = f.cargo_hook(&build, Some(SID), None);
    assert_eq!(decision, "deny", "{reason}");
    assert!(reason.contains("which is under ~/.cache."), "{reason}");
    assert_eq!(
        f.rm_hook(&format!("rm -rf {}", unmarked.display()), Some(SID), None)
            .0,
        "deny"
    );

    // Another session's marked dir: a peer can neither build into it nor remove it.
    let theirs = f.scratch_dir_ok(PEER, None, "cargo-target");
    let build = format!("CARGO_TARGET_DIR={} cargo build", theirs.display());
    assert_eq!(f.cargo_hook(&build, Some(SID), None).0, "deny");
    assert_eq!(
        f.rm_hook(&format!("rm -rf {}", theirs.display()), Some(SID), None)
            .0,
        "deny"
    );
}

#[test]
fn helper_refusals_print_nothing_and_change_nothing() {
    let f = Fixture::new();
    // No session identity.
    let out = f.scratch_dir(None, None, "cargo-target");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    let reason = String::from_utf8_lossy(&out.stderr);
    assert!(reason.contains("CLAUDE_CODE_SESSION_ID") && reason.contains("worktree's target/"));
    assert!(!f.home.join(".cache").exists(), "nothing was created");

    // An escaping name.
    let out = f.scratch_dir(Some(SID), None, "../peer");
    assert_eq!((out.status.code(), out.stdout.is_empty()), (Some(1), true));
    assert!(!f.home.join(".cache").exists());

    // An unsafe root.
    let out = f.scratch_dir(Some(SID), Some(Path::new("/tmp")), "cargo-target");
    assert_eq!((out.status.code(), out.stdout.is_empty()), (Some(1), true));
    assert!(String::from_utf8_lossy(&out.stderr).contains("single-segment"));

    // A marker naming another session, in this id's own dir.
    let session_dir = f.home.join(".cache/loom/session-scratch").join(SID);
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join(MARKER), format!("session={PEER}\n")).unwrap();
    let out = f.scratch_dir(Some(SID), None, "cargo-target");
    assert_eq!((out.status.code(), out.stdout.is_empty()), (Some(1), true));
    assert_eq!(
        std::fs::read_to_string(session_dir.join(MARKER)).unwrap(),
        format!("session={PEER}\n")
    );
    assert!(!session_dir.join("cargo-target").exists());
}

#[test]
fn scratch_commands_reject_roots_that_cannot_be_printed_as_one_path() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let f = Fixture::new();
    let configured = f.external_root().join("build\n");
    std::fs::create_dir(f.repo.join(".loom")).unwrap();
    let config = json!({"guards": {"scratchRoot": configured}});
    std::fs::write(f.repo.join(".loom/config.json"), config.to_string()).unwrap();

    let non_utf8 = f.external_root().join(OsStr::from_bytes(b"build\xff"));
    for (env_root, source) in [(None, "config"), (Some(non_utf8.as_path()), "env")] {
        let out = f.scratch_dir(Some(SID), env_root, "cargo-target");
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8(out.stderr)
            .unwrap()
            .contains("single line of UTF-8"));

        let mut status = f.command(DAEMON);
        status.args(["guards", "status", "--json"]);
        if let Some(path) = env_root {
            status.env("LOOM_GUARD_SCRATCH_ROOT", path);
        }
        let out = Fixture::output(&mut status);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let scratch = &report["scratch"];
        assert_eq!(scratch["source"], source);
        assert_eq!(scratch["value"], json!(env_root.unwrap_or(&configured).to_str()));
        assert!(scratch["root"].is_null());
        assert!(scratch["rejected"]
            .as_str()
            .unwrap()
            .contains("single line of UTF-8"));
        assert!(report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["headline"] == "SCRATCH-ROOT-REJECTED"));
        assert!(!f.external_root().exists(), "allocation created part of the root");
    }
}

#[test]
fn refused_child_leaves_the_unmarked_session_directory_intact() {
    let f = Fixture::new();
    let dir = f.home.join(".cache/loom/session-scratch").join(SID);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("file");
    let link = dir.join("link");
    std::fs::write(&file, "keep").unwrap();
    std::os::unix::fs::symlink(&f.home, &link).unwrap();
    let listing = || {
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = listing();
    for name in ["file", "link"] {
        let out = f.scratch_dir(Some(SID), None, name);
        assert_eq!((out.status.code(), out.stdout.is_empty()), (Some(1), true));
        assert_eq!(listing(), before);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
        assert_eq!(std::fs::read_link(&link).unwrap(), f.home);
    }
}

#[test]
fn guards_status_probes_the_effective_scratch_volume_from_a_subdirectory() {
    const WARN_FREE_GB: u64 = 1;
    let f = Fixture::new();
    let src = f.repo.join("src");
    let config_root = f.root.path().join("configured-volume");
    let inherited = f.root.path().join("launcher-volume");
    let settings = f.root.path().join("settings-volume");
    for dir in [
        &src,
        &inherited,
        &settings,
        &f.repo.join(".loom"),
        &f.repo.join(".claude"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // On Linux procfs provides a distinct volume with zero available space
    // without changing mounts or allocating blocks.
    if cfg!(target_os = "linux") {
        std::os::unix::fs::symlink("/proc", &config_root).unwrap();
        assert_eq!(path_free_gb(&config_root), Some(0));
    } else {
        std::fs::create_dir(&config_root).unwrap();
    }
    let config = json!({
        "guards": {"scratchRoot": config_root},
        "autonomous": {"worktreeReaper": {"diskWarnFreeGb": WARN_FREE_GB}},
    });
    std::fs::write(f.repo.join(".loom/config.json"), config.to_string()).unwrap();

    let check = |cwd: &Path, launcher: Option<&Path>, root: &Path, source, origin: Option<&str>| {
        let mut cmd = f.command(DAEMON);
        cmd.current_dir(cwd)
            .args(["guards", "status", "--json"])
            .env_remove("LOOM_WORKTREE_REAPER_DISK_WARN_GB");
        if let Some(launcher) = launcher {
            cmd.env("LOOM_GUARD_SCRATCH_ROOT", launcher);
        }
        let before = path_free_gb(root).unwrap();
        let out = Fixture::output(&mut cmd);
        let after = path_free_gb(root).unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let scratch = &report["scratch"];
        assert_eq!(scratch["root"], json!(root));
        assert_eq!(scratch["source"], json!(source));
        assert_eq!(scratch["origin"], json!(origin));
        let free = scratch["free_gb"].as_u64().unwrap();
        // Allow for other processes changing the volume's free space.
        assert!(
            (before.min(after)..=before.max(after)).contains(&free),
            "{} reported {free} GiB between readings of {before} and {after} GiB",
            root.display()
        );
        assert_eq!(scratch["warn_free_gb"], WARN_FREE_GB);
        let low = report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["headline"] == "SCRATCH-ROOT-LOW-DISK");
        assert_eq!(low, free < WARN_FREE_GB);
    };
    for cwd in [&f.repo, &src] {
        check(cwd, None, &config_root, "config", Some(".loom/config.json"));
    }
    check(&src, Some(&inherited), &inherited, "env", None);
    let settings_path = f.repo.join(".claude/settings.local.json");
    let set = |value: &Path| {
        let env = json!({"env":{"LOOM_GUARD_SCRATCH_ROOT":value}});
        std::fs::write(&settings_path, env.to_string()).unwrap();
    };
    set(&settings);
    check(
        &src,
        Some(&config_root),
        &settings,
        "env",
        Some("repo .claude/settings.local.json"),
    );
    set(&config_root);
    check(
        &src,
        Some(&inherited),
        &config_root,
        "env",
        Some("repo .claude/settings.local.json"),
    );
    set(Path::new(""));
    check(&src, Some(&inherited), &config_root, "config", Some(".loom/config.json"));
}

#[test]
fn the_hook_forwards_its_stdin_session_id_and_only_that() {
    let f = Fixture::new();
    let child = f.scratch_dir_ok(SID, None, "cargo-target");
    let build = format!("CARGO_TARGET_DIR={} cargo build", child.display());

    // An ambient LOOM_GUARD_SESSION_ID — the hook's own environment, which a
    // shell rc could have exported — is NOT the identity: with nothing on
    // stdin the build is denied.
    let mut cmd = f.command("bash");
    cmd.arg(WORKFLOW_HOOK)
        .env("LOOM_DAEMON_SELF_BIN", DAEMON)
        .env("LOOM_GUARD_SESSION_ID", SID)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child_process = cmd.spawn().unwrap();
    child_process
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({"tool_name": "Bash", "tool_input": {"command": build}, "cwd": f.repo})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let out = child_process.wait_with_output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let v: Value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("expected a deny, got {text}: {e}"));
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny", "{text}");

    // The same session on stdin: admitted.
    assert_eq!(f.cargo_hook(&build, Some(SID), None).0, "allow");
}

/// A forwarded id changes nothing for a build that is not under the scratch
/// root: the hook's `cargo-target-dir guard` call has the same shape as
/// before (the id rides on its environment, never a new argument), so an
/// older daemon that does not read it sees the call it always saw.
#[test]
fn a_build_outside_the_scratch_root_is_unaffected_by_the_forwarded_id() {
    let f = Fixture::new();
    assert_eq!(f.cargo_hook("cargo test -p loom-daemon", Some(SID), None).0, "allow");
    let (decision, reason) = f.cargo_hook("CARGO_TARGET_DIR=/tmp/x cargo test", Some(SID), None);
    assert_eq!(decision, "deny", "{reason}");
    assert!(reason.starts_with("BLOCKED [cargo-target-dir]"), "{reason}");
    assert!(
        !reason.contains("session-scratch root"),
        "no hint off the scratch root: {reason}"
    );
}
