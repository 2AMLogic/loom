//! `loom-daemon sandbox exec` (Issue #17185): the Landlock launcher against
//! the real kernel.
//!
//! Pins what the in-crate unit tests cannot — that the ruleset the kernel
//! actually enforced keeps a command's writes inside the grant: a redirect, a
//! `cp` and a grandchild all get `EACCES` outside it and succeed inside it;
//! that `.git/hooks`, `.git/config`, another worktree and the rest of `$HOME`
//! stay read-only while a linked worktree's `git commit` goes through; the one
//! stderr line and its stable digest; and that the `unsupported` path runs the
//! command unsandboxed.
//!
//! Skips unless `/sys/kernel/security/lsm` lists `landlock`, or when the cargo
//! target dir is under `/tmp`; with `LOOM_TEST_REQUIRE_LANDLOCK` set (CI), each
//! skip fails instead. The fixture lives under the cargo target dir, never
//! `/tmp`: `/tmp` is itself a grant, so a write into a temp dir there would
//! prove nothing about confinement.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_loom-daemon")
}

const SEAM: &str = "LOOM_TEST_SANDBOX_UNSUPPORTED";

/// Opt-in (#17243): when set (any value), [`Fixture::new`] refuses its two
/// skips — each becomes a failure naming its cause, so a runner kernel that
/// loses Landlock (or a target dir that moves under `/tmp`) surfaces as six
/// red tests instead of six silent passes. Set in the `Rust Integration Tests
/// (N/3)` job in `.github/workflows/ci.yml`; unset on a developer's machine,
/// whose kernel may legitimately lack Landlock.
const REQUIRE_LANDLOCK: &str = "LOOM_TEST_REQUIRE_LANDLOCK";

/// `/sys/kernel/security/lsm` lists `landlock`: the kernel has it enabled.
fn kernel_has_landlock() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm")
        .is_ok_and(|list| list.split(',').any(|lsm| lsm.trim() == "landlock"))
}

/// Hermetic `git`: no host config, no inherited hook environment, a fixed
/// identity. Fails the test on a non-zero exit.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Loom Test")
        .env("GIT_AUTHOR_EMAIL", "loom@example.com")
        .env("GIT_COMMITTER_NAME", "Loom Test")
        .env("GIT_COMMITTER_EMAIL", "loom@example.com")
        .output()
        .expect("git spawns");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A fixture no grant covers as a whole: a repository with a linked worktree
/// (the `--worktree`) and a sibling worktree, two scratch dirs, a cargo target
/// dir, a `$HOME` holding one harness dir, a `$TMPDIR`, and `outside/`, which
/// nothing names.
struct Fixture {
    /// Deletes the fixture when the last test using it is done.
    _keep: tempfile::TempDir,
    root: PathBuf,
    worktree: PathBuf,
    other: PathBuf,
    git: PathBuf,
    scratch: PathBuf,
    scratch2: PathBuf,
    target: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    outside: PathBuf,
    seed_rev: String,
}

impl Fixture {
    /// `None` — after saying why — without kernel Landlock, or when the cargo
    /// target dir is under `/tmp`. With [`REQUIRE_LANDLOCK`] set, each skip
    /// panics instead: a test that asserted nothing must not read as a pass.
    fn new() -> Option<Self> {
        if !kernel_has_landlock() {
            return Self::skip("the kernel does not list landlock in /sys/kernel/security/lsm");
        }
        // Cargo sets `CARGO_TARGET_TMPDIR` for integration tests and creates it
        // under the real target dir (the workspace's, not `<crate>/target`).
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let keep =
            tempfile::tempdir_in(&target_dir).expect("a fixture dir under the cargo target dir");
        let root = keep.path().canonicalize().unwrap();
        if root.starts_with("/tmp") {
            return Self::skip(format!(
                "the fixture {} is under /tmp, which the launcher grants",
                root.display()
            ));
        }

        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Loom Test"]);
        git(&repo, &["config", "user.email", "loom@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("seed"), "seed\n").unwrap();
        git(&repo, &["add", "seed"]);
        git(&repo, &["commit", "-q", "-m", "seed"]);
        let seed_rev = git(&repo, &["rev-parse", "HEAD"]);

        let worktree = root.join("issue-1");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature/issue-1",
                worktree.to_str().unwrap(),
            ],
        );
        let other = root.join("other");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature/other",
                other.to_str().unwrap(),
            ],
        );
        std::fs::write(other.join("theirs"), "theirs\n").unwrap();

        let scratch = root.join("scratch");
        let scratch2 = root.join("scratch2");
        let target = root.join("target");
        let home = root.join("home");
        let tmp = root.join("tmp");
        let outside = root.join("outside");
        for dir in [&scratch, &scratch2, &target, &tmp, &outside] {
            std::fs::create_dir(dir).unwrap();
        }
        // `.gemini` is left absent on purpose: an absent harness dir must be
        // dropped from the grant list, not created.
        std::fs::create_dir_all(home.join(".claude")).unwrap();

        Some(Self {
            _keep: keep,
            root,
            worktree,
            other,
            git: repo.join(".git"),
            scratch,
            scratch2,
            target,
            home,
            tmp,
            outside,
            seed_rev,
        })
    }

    /// The skip [`Self::new`] is about to take for `reason`: `None` on a
    /// developer's machine, a panic when [`REQUIRE_LANDLOCK`] is set.
    fn skip(reason: impl std::fmt::Display) -> Option<Self> {
        assert!(
            std::env::var_os(REQUIRE_LANDLOCK).is_none(),
            "{REQUIRE_LANDLOCK} is set, but {reason}, so this test would pass \
             without executing its body"
        );
        eprintln!("skipping: {reason}");
        None
    }

    fn quoted(path: &Path) -> String {
        format!("'{}'", path.display())
    }

    /// The command's environment: `$HOME` and `$TMPDIR` inside the fixture, a
    /// hermetic git identity, the worktree as its cwd, no seam.
    fn env(&self, cmd: &mut Command) {
        cmd.current_dir(&self.worktree)
            .env("HOME", &self.home)
            .env("TMPDIR", &self.tmp)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Loom Test")
            .env("GIT_AUTHOR_EMAIL", "loom@example.com")
            .env("GIT_COMMITTER_NAME", "Loom Test")
            .env("GIT_COMMITTER_EMAIL", "loom@example.com")
            .env_remove(SEAM);
    }

    /// [`Self::env`], launched under `sandbox exec`: `grants` go between the
    /// fixed flags and the `--`, and `seam` asks for the unsupported path.
    fn sandbox(&self, grants: &[&str], seam: bool, program: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(bin());
        self.env(&mut cmd);
        if seam {
            cmd.env(SEAM, "1");
        }
        cmd.args(["sandbox", "exec", "--worktree"])
            .arg(&self.worktree)
            .args(["--scratch"])
            .arg(&self.scratch)
            .args(["--cargo-target"])
            .arg(&self.target)
            .args(grants)
            .arg("--")
            .arg(program)
            .args(args);
        cmd.output().expect("the launcher spawns")
    }

    /// `sandbox exec … -- sh -c <script>`.
    fn sh(&self, script: &str) -> Output {
        self.sandbox(&[], false, "sh", &["-c", script])
    }

    /// The same command with no launcher: the control that proves a denial is
    /// the sandbox's and not the host's.
    fn plain(&self, program: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(program);
        self.env(&mut cmd);
        cmd.args(args).output().expect("the control spawns")
    }

    /// `sh -c <script>` on the unsupported path.
    fn sh_unsupported(&self, script: &str) -> Output {
        self.sandbox(&[], true, "sh", &["-c", script])
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The one `# LOOM_SANDBOX` line of a run, as `(status, abi, ruleset)`.
fn status(out: &Output) -> (String, String, String) {
    let stderr = stderr(out);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("# LOOM_SANDBOX "))
        .collect();
    assert_eq!(lines.len(), 1, "exactly one status line in: {stderr}");
    let fields: Vec<(&str, &str)> = lines[0]
        .split_whitespace()
        .skip(2)
        .map(|field| field.split_once('=').expect("key=value"))
        .collect();
    assert_eq!(
        fields.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
        ["status", "abi", "ruleset"]
    );
    let value = |key: &str| {
        fields
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).to_owned())
            .expect(key)
    };
    (value("status"), value("abi"), value("ruleset"))
}

/// The status of a run the kernel confined: every requested right, or what an
/// older ABI has.
fn confined(out: &Output) -> (String, String) {
    let (status, abi, ruleset) = status(out);
    assert!(matches!(status.as_str(), "enforced" | "partial"), "not confined: {status}");
    assert!(abi.parse::<u32>().is_ok_and(|abi| abi >= 1), "abi={abi}");
    assert_eq!(ruleset.len(), 16, "ruleset={ruleset}");
    assert!(ruleset.bytes().all(|byte| byte.is_ascii_hexdigit()), "ruleset={ruleset}");
    (status, ruleset)
}

/// A denied write: the command fails, says so in the kernel's words, and the
/// file is not there.
fn assert_denied(out: &Output, file: &Path, what: &str) {
    assert!(!out.status.success(), "{what} must fail: {out:?}");
    assert!(stderr(out).contains("Permission denied"), "{what}: {}", stderr(out));
    assert!(!file.exists(), "{what} left {}", file.display());
}

#[test]
fn a_write_outside_the_grant_is_denied_for_a_redirect_a_cp_and_a_grandchild() {
    let Some(f) = Fixture::new() else {
        return;
    };
    let outside = f.outside.display().to_string();
    let seed = f.worktree.join("seed").display().to_string();

    // Control: without the launcher every one of these writes succeeds.
    for script in [
        format!("echo x > {outside}/control-redirect"),
        format!("cp {seed} {outside}/control-cp"),
        format!("sh -c 'echo x > {outside}/control-grandchild'"),
    ] {
        let out = f.plain("sh", &["-c", &script]);
        assert!(out.status.success(), "control {script}: {out:?}");
    }
    assert_eq!(
        std::fs::read_dir(&f.outside).unwrap().count(),
        3,
        "the control must have written outside the grant"
    );

    let cases: [(&str, &str, Vec<String>, &str); 3] = [
        (
            "a redirect",
            "sh",
            vec!["-c".to_owned(), format!("echo x > {outside}/redirect")],
            "redirect",
        ),
        ("a cp", "cp", vec![seed, format!("{outside}/copied")], "copied"),
        (
            "a grandchild",
            "sh",
            vec![
                "-c".to_owned(),
                format!("sh -c 'echo x > {outside}/grandchild'"),
            ],
            "grandchild",
        ),
    ];
    for (what, program, args, file) in cases {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = f.sandbox(&[], false, program, &args);
        assert_denied(&out, &f.outside.join(file), what);
        confined(&out);
    }
}

#[test]
fn a_write_inside_the_grant_succeeds_wherever_it_is_named() {
    let Some(f) = Fixture::new() else {
        return;
    };
    let (wt, scratch, target, tmp, home) = (
        Fixture::quoted(&f.worktree),
        Fixture::quoted(&f.scratch),
        Fixture::quoted(&f.target),
        Fixture::quoted(&f.tmp),
        Fixture::quoted(&f.home),
    );
    let out = f.sh(&format!(
        "echo x > {wt}/file && cp {wt}/file {scratch}/copy && echo y > {target}/bin \
         && echo z > {tmp}/t && echo h > {home}/.claude/state.json \
         && echo n > /dev/null && cat /dev/null && echo ok"
    ));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "ok\n");
    for file in [
        f.worktree.join("file"),
        f.scratch.join("copy"),
        f.target.join("bin"),
        f.tmp.join("t"),
        f.home.join(".claude/state.json"),
    ] {
        assert!(file.is_file(), "{} was not written", file.display());
    }
    assert!(
        !f.home.join(".gemini").exists(),
        "an absent harness dir must be skipped, not created"
    );
    assert_eq!(stdout(&f.sh("cat /dev/null")), "");
    confined(&out);
}

#[test]
fn a_linked_worktree_commits_while_the_rest_of_git_stays_read_only() {
    let Some(f) = Fixture::new() else {
        return;
    };
    let (wt, git_dir, other) =
        (Fixture::quoted(&f.worktree), Fixture::quoted(&f.git), Fixture::quoted(&f.other));
    let config_before = std::fs::read_to_string(f.git.join("config")).unwrap();
    let out = f.sh(&format!(
        "echo change > {wt}/seed && git add seed && git commit -q -m inside && git log -1 --format=%s"
    ));
    assert!(out.status.success(), "git commit in the worktree: {out:?}");
    assert_eq!(stdout(&out).trim(), "inside");
    assert_ne!(
        git(&f.worktree, &["rev-parse", "HEAD"]),
        f.seed_rev,
        "the commit must have advanced the branch"
    );
    confined(&out);

    for (what, script, leak) in [
        (
            "appending to .git/config",
            format!("echo x >> {git_dir}/config"),
            f.git.join("config"),
        ),
        (
            "creating a hook",
            format!("touch {git_dir}/hooks/leak"),
            f.git.join("hooks/leak"),
        ),
        (
            "another worktree's git dir",
            format!("echo x > {git_dir}/worktrees/other/leak"),
            f.git.join("worktrees/other/leak"),
        ),
        (
            "another worktree's tree",
            format!("echo x > {other}/leak"),
            f.other.join("leak"),
        ),
    ] {
        let before = leak.exists().then(|| std::fs::read(&leak).unwrap());
        let out = f.sh(&script);
        assert!(!out.status.success(), "{what} must fail: {out:?}");
        assert!(stderr(&out).contains("Permission denied"), "{what}: {out:?}");
        let after = leak.exists().then(|| std::fs::read(&leak).unwrap());
        assert_eq!(before, after, "{what} changed {}", leak.display());
    }
    assert_eq!(config_before, std::fs::read_to_string(f.git.join("config")).unwrap());

    // The shared entries a worktree writes are writable, and so is its own.
    for (what, path) in [
        ("a loose object", "objects/probe"),
        ("a ref", "refs/heads/sandbox-probe"),
        ("a reflog", "logs/probe"),
        ("the worktree's own git dir", "worktrees/issue-1/probe"),
    ] {
        let path = f.git.join(path);
        let out = f.sh(&format!("echo probe > {}", Fixture::quoted(&path)));
        assert!(out.status.success(), "writing {what}: {out:?}");
        assert!(path.is_file(), "{what} was not written");
    }
}

#[test]
fn the_status_line_is_one_line_and_its_digest_is_stable() {
    let Some(f) = Fixture::new() else {
        return;
    };
    let quiet = f.sh("echo hi");
    assert_eq!(stdout(&quiet), "hi\n", "stdout is the command's own");
    let (token, abi, ruleset) = status(&quiet);
    assert!(matches!(token.as_str(), "enforced" | "partial"), "not confined: {token}");
    assert_eq!(
        stderr(&quiet).trim_end(),
        format!("# LOOM_SANDBOX status={token} abi={abi} ruleset={ruleset}"),
        "a quiet command leaves the status line as the only stderr"
    );
    assert!(abi.parse::<u32>().is_ok_and(|abi| abi >= 1), "abi={abi}");
    assert_eq!(ruleset.len(), 16, "ruleset={ruleset}");
    assert!(ruleset.bytes().all(|byte| byte.is_ascii_hexdigit()), "ruleset={ruleset}");
    let exit = f.sh("exit 42");
    assert_eq!(exit.status.code(), Some(42), "the exit status is the command's");

    assert_eq!(confined(&f.sh("true")).1, ruleset, "equal inputs, equal digest");
    let (a, b) = (f.scratch.display().to_string(), f.scratch2.display().to_string());
    let ab = confined(&f.sandbox(&["--scratch", &a, "--scratch", &b], false, "true", &[])).1;
    assert_eq!(
        ab,
        confined(&f.sandbox(&["--scratch", &b, "--scratch", &a], false, "true", &[])).1,
        "the digest does not depend on flag order"
    );
    assert_ne!(ab, ruleset, "one grant more is one digest different");
}

#[test]
fn the_unsupported_seam_runs_the_command_unsandboxed_and_says_so() {
    let Some(f) = Fixture::new() else {
        return;
    };
    let outside = f.outside.display().to_string();
    let out = f.sh_unsupported(&format!("echo x > {outside}/probe && echo ran"));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "ran\n");
    assert!(f.outside.join("probe").is_file(), "nothing was confined");
    assert_eq!(
        status(&out),
        ("unsupported".to_owned(), "none".to_owned(), confined(&f.sh("true")).1),
        "the seam changes the verdict, not the grant list"
    );
}

#[test]
fn a_grant_that_is_not_a_directory_is_refused_and_nothing_runs() {
    let Some(f) = Fixture::new() else {
        return;
    };
    let sentinel = f.root.join("ran");
    let touch = format!("touch {}", Fixture::quoted(&sentinel));
    let refused = |flag: &str, path: &Path| {
        let mut cmd = Command::new(bin());
        cmd.args(["sandbox", "exec"]);
        if flag != "--worktree" {
            // Without a valid `--worktree`, clap rejects the command first.
            cmd.arg("--worktree").arg(&f.worktree);
        }
        let out = cmd
            .arg(flag)
            .arg(path)
            .args(["--", "sh", "-c", &touch])
            .env_remove(SEAM)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{flag} {} must be refused", path.display());
        let stderr = stderr(&out);
        assert!(stderr.contains(flag), "the refusal must name the flag: {stderr}");
        assert!(!stderr.contains("# LOOM_SANDBOX"), "nothing was launched: {stderr}");
        assert!(!sentinel.exists(), "the command ran anyway");
    };
    refused("--worktree", &f.root.join("nope"));
    refused("--worktree", &f.worktree.join("seed"));
    // A primary checkout would leave `.git/hooks` and `.git/config` writable.
    refused("--worktree", f.git.parent().unwrap());
    refused("--scratch", &f.worktree.join("seed"));
    refused("--cargo-target", &f.root.join("nope"));

    let out = Command::new(bin())
        .args(["sandbox", "exec", "--worktree"])
        .arg(&f.worktree)
        .args(["--"])
        .env_remove(SEAM)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "no command is a usage error: {out:?}");
    assert!(!sentinel.exists());
}
