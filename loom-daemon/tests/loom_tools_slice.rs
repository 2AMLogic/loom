//! `loom-tools` slice parity and mode gate (#12938, design
//! `docs/design/loom-tools-cli-boundary.md` §7.3, §10.2, §10.3).
//!
//! Runs the real `loom-tools` and `loom-daemon` binaries on the same inputs and
//! compares stdout and exit codes. The §7.3 resolution table itself is covered
//! by the unit tests in `src/tools_mode.rs`.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const TOOLS: &str = env!("CARGO_BIN_EXE_loom-tools");
const DAEMON: &str = env!("CARGO_BIN_EXE_loom-daemon");

/// A clean environment: no inherited mode, routing or forge credential.
fn base(bin: &str, home: &Path, cwd: &Path) -> Command {
    let mut c = Command::new(bin);
    c.current_dir(cwd)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("LOOM_MODE", "session");
    c
}

fn run(mut c: Command, stdin: Option<&str>) -> Output {
    c.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    if let Some(s) = stdin {
        child.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
    }
    child.wait_with_output().unwrap()
}

/// Run both binaries with the same args/stdin/cwd and assert identical stdout
/// and exit code; returns the tools output.
fn parity(args: &[&str], stdin: Option<&str>, cwd: &Path, home: &Path) -> Output {
    parity_env(args, &[], stdin, cwd, home)
}

/// [`parity`] with the same extra environment variables set on both binaries.
fn parity_env(
    args: &[&str],
    env: &[(&str, &str)],
    stdin: Option<&str>,
    cwd: &Path,
    home: &Path,
) -> Output {
    let go = |bin: &str| {
        let mut c = base(bin, home, cwd);
        c.args(args);
        for (key, value) in env {
            c.env(key, value);
        }
        run(c, stdin)
    };
    let t = go(TOOLS);
    let d = go(DAEMON);
    assert_eq!(t.status.code(), d.status.code(), "exit code differs for {args:?}");
    assert_eq!(
        String::from_utf8_lossy(&t.stdout),
        String::from_utf8_lossy(&d.stdout),
        "stdout differs for {args:?}"
    );
    t
}

#[test]
fn strip_ansi_stdin_and_file_match_loom_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let input = "\x1b[31mred\x1b[0m line\nplain\nplain\n\x1b[2K\rspinner\n";
    parity(&["strip-ansi"], Some(input), tmp.path(), tmp.path());
    let f = tmp.path().join("log.txt");
    std::fs::write(&f, input).unwrap();
    let out = parity(&["strip-ansi", "--file", f.to_str().unwrap()], None, tmp.path(), tmp.path());
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains('\x1b'));
}

#[test]
fn checkpoint_stages_match_loom_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    parity(&["checkpoint", "stages"], None, tmp.path(), tmp.path());
    let out = parity(&["checkpoint", "stages", "--json"], None, tmp.path(), tmp.path());
    assert!(out.status.success());
}

fn worktree_fixture_git(home: &Path, repo: &Path, args: &[&str]) -> Output {
    let mut command = base("git", home, repo);
    command.args(args);
    let output = run(command, None);
    assert!(output.status.success(), "{output:?}");
    output
}

fn init_worktree_fixture(home: &Path, repo: &Path) {
    std::fs::create_dir(repo).unwrap();
    worktree_fixture_git(home, repo, &["init", "-q", "-b", "main"]);
    worktree_fixture_git(
        home,
        repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    );
}

#[test]
fn worktree_check_runs_offline_with_spaces_and_no_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("primary checkout");
    let worktree = tmp.path().join("linked checkout");
    init_worktree_fixture(tmp.path(), &repo);
    worktree_fixture_git(
        tmp.path(),
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            worktree.to_str().unwrap(),
        ],
    );
    let args = ["worktree-check", "--porcelain"];
    let tools = run(
        {
            let mut command = base(TOOLS, tmp.path(), &worktree);
            command.env_remove("LOOM_MODE").args(args);
            command
        },
        None,
    );
    let daemon = run(
        {
            let mut command = base(DAEMON, tmp.path(), &worktree);
            command.args(args);
            command
        },
        None,
    );
    assert!(daemon.status.success(), "{daemon:?}");
    assert_eq!(tools.status.code(), daemon.status.code(), "{tools:?}");
    assert_eq!(tools.stdout, daemon.stdout);
    assert_eq!(tools.stderr, daemon.stderr);
    assert!(String::from_utf8_lossy(&tools.stdout).contains("primary checkout"));
}

#[cfg(unix)]
#[test]
fn worktree_closed_branch_reads_follow_tools_mode() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("branch fixture");
    init_worktree_fixture(tmp.path(), &repo);
    let git = |args: &[&str]| worktree_fixture_git(tmp.path(), &repo, args);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/acme/fixture.git",
    ]);
    git(&["update-ref", "refs/remotes/origin/feature/example", "HEAD"]);
    let head = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout).unwrap();
    let payload = serde_json::json!([{"headRefOid":head.trim(), "number":19, "state":"CLOSED", "mergedAt":null}]);

    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    let log = tmp.path().join("read.log");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
test "$1 $2" = 'pr list' || exit 90
printf '%s\n' "${GH_CONFIG_DIR:-session}" >> "$FIXTURE_LOG"
if test "$FIXTURE_FAIL" = 1; then exit 1; fi
printf '%s\n' "$FIXTURE_RESPONSE"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let gateway = tmp.path().join(".loom/gh-config-gateway");
    let profile = gateway.join("acme");
    std::fs::create_dir_all(&profile).unwrap();
    for path in [&gateway, &profile] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let hosts = profile.join("hosts.yml");
    std::fs::write(&hosts, "github.com: {}\n").unwrap();
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o600)).unwrap();
    let marker = gateway.join("gh-ok");
    std::fs::write(&marker, gh.canonicalize().unwrap().to_str().unwrap()).unwrap();
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();

    let decision = |binary, mode, fail, response, branch| {
        let mut command = base(binary, tmp.path(), &repo);
        command
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LOOM_MODE", mode)
            .env("FIXTURE_LOG", &log)
            .env("FIXTURE_FAIL", fail)
            .env("FIXTURE_RESPONSE", response);
        if binary == TOOLS {
            command.env("LOOM_GH_GATEWAY_DIR", &gateway);
        }
        worktree_closed_pr_args(&mut command, &repo, branch);
        run(command, None)
    };
    let closed_at_tip = payload.to_string();
    let closed_at_tip: &str = &closed_at_tip;
    let legacy = decision(DAEMON, "invalid", "0", closed_at_tip, "feature/example");
    assert_eq!(legacy.status.code(), Some(1), "{legacy:?}");
    for mode in ["session", "fleet"] {
        let tools = decision(TOOLS, mode, "0", closed_at_tip, "feature/example");
        assert_eq!(tools.status.code(), Some(1), "{tools:?}");
        assert_eq!(tools.stdout, legacy.stdout);
    }
    let failure = decision(TOOLS, "fleet", "1", closed_at_tip, "feature/example");
    assert_eq!(failure.status.code(), Some(0), "{failure:?}");
    assert!(failure.stdout.is_empty());
    // Answered, and nothing closed at the tip: 0, with no document on fd 3.
    let not_closed = decision(TOOLS, "session", "0", "[]", "feature/example");
    assert_eq!(not_closed.status.code(), Some(0), "{not_closed:?}");
    assert!(not_closed.stdout.is_empty(), "{not_closed:?}");
    let absent_tip = decision(TOOLS, "invalid", "0", closed_at_tip, "feature/absent");
    assert!(absent_tip.status.success(), "{absent_tip:?}");
    assert!(absent_tip.stdout.is_empty(), "{absent_tip:?}");
    assert_eq!(
        std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "session",
            "session",
            profile.to_str().unwrap(),
            profile.to_str().unwrap(),
            "session"
        ]
    );

    // #15650: a mode the tools binary cannot resolve is neither a refusal (1)
    // nor a decision (0). `worktree.sh` refuses on 1 alone, so a mode error
    // must not answer 1: it is "could not run", the complaint on stderr,
    // nothing on the fd-3 channel, and no forge read attempted.
    let unresolved = |mode: Option<&str>, gateway_dir: Option<&Path>| {
        let mut command = base(TOOLS, tmp.path(), &repo);
        command.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        match mode {
            Some(mode) => command.env("LOOM_MODE", mode),
            None => command.env_remove("LOOM_MODE"),
        };
        match gateway_dir {
            Some(dir) => command.env("LOOM_GH_GATEWAY_DIR", dir),
            None => command.env_remove("LOOM_GH_GATEWAY_DIR"),
        };
        worktree_closed_pr_args(&mut command, &repo, "feature/example");
        run(command, None)
    };
    let reads_before = std::fs::read(&log).unwrap();
    let missing_gateway = tmp.path().join("no-such-gateway");
    for (output, complaint) in [
        (unresolved(None, None), "`mode` is unset"),
        (unresolved(Some("invalid"), Some(&gateway)), "invalid mode"),
        (unresolved(Some("fleet"), None), "no fleet route is configured"),
        (
            unresolved(Some("fleet"), Some(&missing_gateway)),
            "is not an existing absolute directory",
        ),
    ] {
        assert_worktree_mode_could_not_run(&output, complaint);
    }
    assert_eq!(std::fs::read(&log).unwrap(), reads_before);

    let open_pr = |binary, mode| {
        let mut command = base(binary, tmp.path(), &repo);
        command
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LOOM_MODE", mode)
            .env("FIXTURE_LOG", &log)
            .env("FIXTURE_FAIL", "1")
            .args(["worktree-open-pr", "--branch", "feature/example", "--repo"])
            .arg(&repo);
        run(command, None)
    };
    for (binary, mode) in [(TOOLS, "session"), (DAEMON, "invalid")] {
        let failure = open_pr(binary, mode);
        assert!(failure.status.success(), "{failure:?}");
        assert_eq!(failure.stdout, b"STATUS\tunavailable\n");
    }
    let reads_before = std::fs::read(&log).unwrap();
    assert_invalid_worktree_mode(&open_pr(TOOLS, "invalid"));
    assert_eq!(std::fs::read(log).unwrap(), reads_before);
}

/// The `worktree-closed-pr-branch` argv shared by the test's two closures.
#[cfg(unix)]
fn worktree_closed_pr_args(command: &mut Command, repo: &Path, branch: &str) {
    command
        .args([
            "worktree-closed-pr-branch",
            "--branch",
            branch,
            "--issue",
            "42",
            "--base-display",
            "main",
            "--json-output",
            "true",
        ])
        .arg("--repo-root")
        .arg(repo);
}

/// #15650: a mode the tools binary cannot resolve is "could not run" (2),
/// never the refusal 1 stands for. Its complaint is on stderr and the fd-3
/// channel stays empty — there is no refusal to report.
#[cfg(unix)]
fn assert_worktree_mode_could_not_run(output: &Output, complaint: &str) {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(complaint), "{stderr}");
    assert!(stderr.contains("did not run"), "{stderr}");
}

#[cfg(unix)]
fn assert_invalid_worktree_mode(output: &Output) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid"), "{stderr}");
    assert!(stderr.contains("LOOM_MODE"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn worktree_existing_uses_the_primary_mode_and_the_linked_git_context() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let primary = home.join("primary checkout");
    let linked = primary.join(".loom/worktrees/issue-42");
    let origin = home.join("bare origin");
    let bin = home.join("bin");
    let log = home.join("forge-cwd.log");
    let branch = "feature/issue-42";
    init_worktree_fixture(home, &primary);
    let git = |args: &[&str]| worktree_fixture_git(home, &primary, args);
    git(&["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        branch,
        linked.to_str().unwrap(),
    ]);
    std::fs::write(linked.join("work.txt"), "unique work\n").unwrap();
    worktree_fixture_git(home, &linked, &["add", "work.txt"]);
    worktree_fixture_git(
        home,
        &linked,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "unique work",
        ],
    );
    git(&["push", "-q", "origin", "main", branch]);
    git(&[
        "branch",
        "--set-upstream-to",
        "origin/feature/issue-42",
        branch,
    ]);
    std::fs::write(primary.join(".git/info/exclude"), ".loom-managed\n.loom/\n").unwrap();
    let head = String::from_utf8(git(&["rev-parse", branch]).stdout).unwrap();
    let payload = serde_json::json!([{"headRefOid": head.trim(), "number": 19}]).to_string();

    std::fs::create_dir(primary.join(".loom-local")).unwrap();
    std::fs::write(primary.join(".loom-local/local.json"), r#"{"mode":"session"}"#).unwrap();
    std::fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
test "$1 $2 $3 $4 $5 $6" = 'pr list --head feature/issue-42 --state merged' || exit 90
pwd -P >> "$FIXTURE_LOG"
printf '%s\n' "$FIXTURE_RESPONSE"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let decision = |binary, mode: Option<&str>| {
        let mut command = base(binary, home, &primary);
        command.env_remove("LOOM_MODE");
        if let Some(mode) = mode {
            command.env("LOOM_MODE", mode);
        }
        command
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("FIXTURE_LOG", &log)
            .env("FIXTURE_RESPONSE", &payload)
            .args([
                "worktree-existing",
                "--issue",
                "42",
                "--branch",
                branch,
                "--default-branch",
                "main",
                "--base-ref",
                "origin/main",
                "--base-display",
                "origin/main",
                "--repo",
            ])
            .arg(&primary)
            .arg("--worktree")
            .arg(&linked);
        run(command, None)
    };

    let invalid = decision(TOOLS, Some("invalid"));
    assert_invalid_worktree_mode(&invalid);
    assert!(!log.exists(), "{invalid:?}");
    assert!(!linked.join(".loom-managed").exists(), "{invalid:?}");
    assert_eq!(git(&["rev-parse", branch]).stdout, head.as_bytes());

    let tools = decision(TOOLS, None);
    assert!(tools.status.success(), "{tools:?}");
    assert!(
        String::from_utf8_lossy(&tools.stdout).contains("preserving existing work"),
        "{tools:?}"
    );
    assert!(linked.join(".loom-managed").is_file());
    assert_eq!(git(&["rev-parse", branch]).stdout, head.as_bytes());
    let legacy = decision(DAEMON, Some("invalid"));
    assert!(legacy.status.success(), "{legacy:?}");
    assert_eq!(tools.stdout, legacy.stdout);
    let linked = linked.canonicalize().unwrap();
    let reads = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        reads.lines().collect::<Vec<_>>(),
        [linked.to_str().unwrap(), linked.to_str().unwrap()]
    );

    let mut removal = base(TOOLS, home, &primary);
    removal
        .env("LOOM_MODE", "invalid")
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("FIXTURE_LOG", &log)
        .args(["worktree-remove", "42", "--json"]);
    let removal = run(removal, None);
    assert_eq!(removal.status.code(), Some(1), "{removal:?}");
    assert!(String::from_utf8_lossy(&removal.stderr).contains("invalid mode"), "{removal:?}");
    let report: serde_json::Value = serde_json::from_slice(&removal.stdout).unwrap();
    assert_eq!(report["success"], false);
    assert_eq!(report["removed"], true);
    assert_eq!(report["branchStatus"], "kept");
    assert!(!linked.exists());
    assert_eq!(git(&["rev-parse", branch]).stdout, head.as_bytes());
    assert_eq!(std::fs::read_to_string(log).unwrap(), reads);
}

#[test]
fn worktree_capabilities_match_both_binaries_and_the_migrated_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let capabilities = |binary, args: &[&str]| {
        let mut command = base(binary, tmp.path(), tmp.path());
        command.args(args);
        let output = run(command, None);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["tools_commands"]
            .clone()
    };
    let tools = capabilities(TOOLS, &["capabilities", "--json"]);
    let daemon = capabilities(DAEMON, &["install-compat", "show", "--json"]);
    assert_eq!(tools, daemon);
    let mut worktree_commands: Vec<_> = tools
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .filter(|name| name.starts_with("worktree-"))
        .collect();
    worktree_commands.sort_unstable();
    assert_eq!(
        worktree_commands,
        [
            "worktree-base",
            "worktree-branch-conflict",
            "worktree-branch-reuse",
            "worktree-check",
            "worktree-cleanup",
            "worktree-closed-pr-branch",
            "worktree-existing",
            "worktree-link",
            "worktree-lock",
            "worktree-open-pr",
            "worktree-remove",
            "worktree-sparse",
            "worktree-submodules",
        ]
    );
}

#[test]
fn checkpoint_write_read_clear_match_loom_daemon() {
    let home = tempfile::tempdir().unwrap();
    let wt_t = tempfile::tempdir().unwrap();
    let wt_d = tempfile::tempdir().unwrap();
    let args = |wt: &Path| {
        vec![
            "checkpoint".to_string(),
            "write".into(),
            "--stage".into(),
            "implementing".into(),
            "--files-changed".into(),
            "3".into(),
            "--worktree".into(),
            wt.display().to_string(),
            "--quiet".into(),
        ]
    };
    for (bin, wt) in [(TOOLS, wt_t.path()), (DAEMON, wt_d.path())] {
        let o = run(
            {
                let mut c = base(bin, home.path(), wt);
                c.args(args(wt));
                c
            },
            None,
        );
        assert_eq!(o.status.code(), Some(0), "{bin}: {}", String::from_utf8_lossy(&o.stderr));
    }
    // Read through each binary, cwd as the worktree (no --worktree flag). The
    // timestamps differ between the two worktrees, so compare with the
    // timestamp and age lines removed.
    let read = |bin: &str, wt: &Path| {
        let o = run(
            {
                let mut c = base(bin, home.path(), wt);
                c.args(["checkpoint", "read"]);
                c
            },
            None,
        );
        assert_eq!(o.status.code(), Some(0), "{bin}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|l| !l.contains("timestamp=") && !l.trim_start().starts_with("Age:"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (rt, rd) = (read(TOOLS, wt_t.path()), read(DAEMON, wt_d.path()));
    assert_eq!(rt, rd);
    assert!(rt.contains("Files changed: 3"), "{rt}");
    for (bin, wt) in [(TOOLS, wt_t.path()), (DAEMON, wt_d.path())] {
        let o = run(
            {
                let mut c = base(bin, home.path(), wt);
                c.args(["checkpoint", "clear", "--quiet"]);
                c
            },
            None,
        );
        assert_eq!(o.status.code(), Some(0));
    }
    // A missing checkpoint reads the same way from both.
    parity(&["checkpoint", "read", "--json"], None, wt_t.path(), home.path());
}

#[test]
fn checkpoint_read_with_issue_and_no_credential_fails_open() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let o = run(
        {
            let mut c = base(TOOLS, home.path(), wt.path());
            c.args([
                "checkpoint",
                "write",
                "--stage",
                "implementing",
                "--issue",
                "4242",
                "--quiet",
            ]);
            c
        },
        None,
    );
    assert_eq!(o.status.code(), Some(0));
    let o = run(
        {
            let mut c = base(TOOLS, home.path(), wt.path());
            c.args(["checkpoint", "read", "--json"]);
            c
        },
        None,
    );
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["issue_state"], "unknown", "{v}");
    assert_eq!(v["stale"], false, "unknown is treated as open: {v}");
}

#[test]
fn checkpoint_read_with_unset_mode_and_fleet_variables_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    let mut c = base(TOOLS, home.path(), wt.path());
    c.env_remove("LOOM_MODE")
        .env("LOOM_GH_GATEWAY_DIR", gw.path())
        .args(["checkpoint", "read"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("LOOM_GH_GATEWAY_DIR") && err.contains("LOOM_MODE=session"),
        "{err}"
    );
}

#[test]
fn config_get_mode_works_with_mode_unset() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let mut c = base(TOOLS, home.path(), wt.path());
    c.env_remove("LOOM_MODE").args(["config", "get", "mode"]);
    let o = run(c, None);
    assert_eq!(
        o.status.code(),
        Some(1),
        "key unset exits 1: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["found"], false);
}

// ---- #14395: forge reads ------------------------------------------------
//
// `base()` gives a clean install: no `loom-daemon` on PATH, no fleet routing,
// no forge credential. Each case runs the real `loom-tools forge <verb>`.

/// Verbs whose answer is a nonzero exit or a stdin-derived line need no forge
/// at all; both roots must agree on stdout and on the exit code, including
/// exit 1 as data.
#[test]
fn forge_reads_match_loom_daemon_including_exit_codes_as_data() {
    let tmp = tempfile::tempdir().unwrap();
    // `OK` (exit 0) and `REJECT` (exit 1: the data answer) for stdin bodies.
    let ok = parity(
        &["forge", "verdict-body-check"],
        Some("Reviewed the diff and the tests; the change is sound.\n"),
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(ok.status.code(), Some(0));
    let reject = parity(&["forge", "verdict-body-check"], Some("-\n"), tmp.path(), tmp.path());
    assert_eq!(reject.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&reject.stdout).contains("REJECT"));
    // Not a fleet login: exit 1, nothing on stdout.
    let fleet = parity(&["forge", "is-fleet", "some-human"], None, tmp.path(), tmp.path());
    assert_eq!(fleet.status.code(), Some(1));
    assert!(fleet.stdout.is_empty());
    parity(&["forge", "dashboard-link", "acme/widgets", "7"], None, tmp.path(), tmp.path());
    parity(
        &["forge", "dashboard-link", "acme/widgets", "7", "--pr"],
        None,
        tmp.path(),
        tmp.path(),
    );
}

/// #14519: the shared write verbs are served. Without a usable forge
/// credential (`gh` with no auth config) both roots fail identically on the
/// one shared handler and write nothing; the exit code is the handler's, not
/// the refusal's. Each case gets a fresh home so a held verdict lock (an
/// expected local success) cannot leak into the next case.
#[test]
fn shared_write_verbs_are_served_and_fail_identically_without_a_forge() {
    for (args, stdin) in [
        (
            &[
                "forge",
                "comment",
                "7",
                "--body",
                "x",
                "--repo",
                "acme/widgets",
            ][..],
            None,
        ),
        (
            &[
                "forge",
                "comment",
                "7",
                "--repo",
                "acme/widgets",
                "--body-file",
                "-",
            ],
            Some("body from stdin\n"),
        ),
        (
            &[
                "forge",
                "create-issue",
                "--title",
                "T",
                "--body",
                "B",
                "--repo",
                "acme/widgets",
                "--json",
            ],
            None,
        ),
        (&["forge", "rerun", "12345", "--repo", "acme/widgets"], None),
        (
            &[
                "forge",
                "verdict-labels",
                "7",
                "--repo",
                "acme/widgets",
                "--verdict",
                "approved",
                "--sha",
                "0123456789abcdef0123456789abcdef01234567",
            ],
            None,
        ),
        (
            &[
                "forge",
                "verdict-reconcile",
                "7",
                "--repo",
                "acme/widgets",
                "--verdict",
                "approved",
                "--sha",
                "a",
            ],
            None,
        ),
        (
            // Idempotent and forge-free: the acquire/contention/release
            // lifecycle itself is covered offline below.
            &[
                "forge",
                "verdict-lock",
                "release",
                "7",
                "--repo",
                "acme/widgets",
            ],
            None,
        ),
        (
            &[
                "forge",
                "doctor-handback",
                "7",
                "--expected-head-sha",
                "a",
                "--repo",
                "acme/widgets",
            ],
            None,
        ),
        (&["forge", "auto-merge", "7"], None),
        (&["forge", "disable-auto-merge", "7"], None),
        (
            &[
                "forge",
                "parent",
                "link",
                "--parent",
                "1",
                "--child",
                "2",
                "--repo",
                "acme/widgets",
            ],
            None,
        ),
        (
            // `child_number` vetoes a cross-repo child before any forge call:
            // nothing is written, identically from both roots.
            &[
                "forge",
                "parent",
                "link",
                "--parent",
                "1",
                "--child",
                "other/repo#2",
                "--repo",
                "acme/widgets",
            ],
            None,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let o = parity(args, stdin, tmp.path(), tmp.path());
        assert_ne!(
            o.status.code(),
            Some(64),
            "{args:?} must be served, not refused: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&o.stderr).contains("#14520"),
            "{args:?} must not hit the merge-queue refusal"
        );
    }
}

#[test]
fn forge_operator_holds_is_daemon_only() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let roster = root.join("fleet.json");
    let gh = root.join("gh");
    let log = root.join("forge-reads.log");
    let fixture = serde_json::json!({
        "_generated": { "schema_version": 1 },
        "root": root,
        "config": { "defaults": {} },
        "state": {},
        "repos": [{
            "name": "widgets",
            "remote": "https://github.com/acme/widgets",
            "fleet": true,
            "weight": 1
        }]
    });
    std::fs::write(&roster, fixture.to_string()).unwrap();
    std::fs::write(
        &gh,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$READ_LOG"
case "$*" in
    'api '*repos/acme/widgets/pulls\?*)
        printf 'HTTP/2.0 200 OK\r\nx-ratelimit-remaining: 4000\r\n\r\n[]\n'
        ;;
    *) exit 98 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let invoke = |bin| {
        let mut cmd = base(bin, root, root);
        cmd.env("LOOM_GH_BIN", &gh)
            .env("LOOM_LISTING_CACHE_DIR", root.join("listing"))
            .env("READ_LOG", &log)
            .args(["forge", "operator-holds", "--fleet-json"])
            .arg(&roster);
        run(cmd, None)
    };
    let refused = invoke(TOOLS);
    let err = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(
        refused.status.code(),
        Some(loom_daemon::cli::EX_WRITE_VERB_NOT_MIGRATED),
        "{err}"
    );
    assert!(err.contains("use `loom-daemon forge operator-holds`"), "{err}");
    assert!(refused.stdout.is_empty());
    assert!(!log.exists(), "loom-tools must refuse before reaching the forge");

    let allowed = invoke(DAEMON);
    assert!(allowed.status.success(), "{}", String::from_utf8_lossy(&allowed.stderr));
    let output: serde_json::Value = serde_json::from_slice(&allowed.stdout).unwrap();
    assert_eq!(output["complete"], true);
    assert_eq!(output["repos_examined"], 1);
    assert_eq!(output["repos"][0]["repo"], "acme/widgets");
    let reads = std::fs::read_to_string(log).unwrap();
    assert_eq!(reads.lines().count(), 1, "{reads}");
    assert!(reads.contains("repos/acme/widgets/pulls?"), "{reads}");
}

/// Design §7.3 / §10.3: a forge-reaching read resolves `mode` first. An
/// inherited gateway variable with `mode` unset is the actionable error, not a
/// silently honored (or shed) route.
#[test]
fn forge_read_with_unset_mode_and_fleet_variables_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    let mut c = base(TOOLS, home.path(), wt.path());
    c.env_remove("LOOM_MODE")
        .env("LOOM_GH_GATEWAY_DIR", gw.path())
        .args(["forge", "is-fleet", "some-human"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("LOOM_GH_GATEWAY_DIR") && err.contains("LOOM_MODE=session"),
        "{err}"
    );
    assert!(o.stdout.is_empty());
    // A verb with no forge call (stdin in, one line out) is not gated.
    let mut c = base(TOOLS, home.path(), wt.path());
    c.env_remove("LOOM_MODE")
        .env("LOOM_GH_GATEWAY_DIR", gw.path())
        .args(["forge", "verdict-body-check"]);
    let o = run(c, Some("-\n"));
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stdout).contains("REJECT"));
}

/// `capabilities --json` is the one capability source: it lists the forge
/// verbs served by #14395, #14519 and #14520. `install-compat show --json`
/// prints the same list.
#[test]
fn capabilities_list_the_served_forge_verbs() {
    let tmp = tempfile::tempdir().unwrap();
    let t = run(
        {
            let mut c = base(TOOLS, tmp.path(), tmp.path());
            c.args(["capabilities", "--json"]);
            c
        },
        None,
    );
    assert_eq!(t.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&t.stdout).unwrap();
    let cmds: Vec<&str> = v["tools_commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    for command in [
        "champion-hold classify",
        "champion-hold merge-failed-marker",
        "champion-hold ratification",
        "champion-hold self-release-calibration",
        "curation-complete",
        "notify-cleared-blockers",
        "forge check-claim",
        "forge wait-checks",
        "forge merge-queue status",
        "forge merge-queue forecast",
        "forge merge-queue enqueue",
        "forge merge-queue dequeue",
        "forge merge-queue reconcile",
        "forge merge-queue handoff",
        "forge merge-queue step",
        "forge merge-queue revoke",
        "forge merge-queue group-check",
        "forge merge-queue authorize-check",
        "forge issue",
    ] {
        assert!(cmds.contains(&command), "{command} missing from {cmds:?}");
    }
    // #14519: the shared non-queue writes are served.
    for write in [
        "forge comment",
        "forge create-issue",
        "forge rerun",
        "forge auto-merge",
        "forge disable-auto-merge",
        "forge verdict-labels",
        "forge verdict-reconcile",
        "forge verdict-lock",
        "forge doctor-handback",
        "forge journal-ci-refusal",
        "forge parent link",
    ] {
        assert!(cmds.contains(&write), "{write} missing from {cmds:?}");
    }
    let d = run(
        {
            let mut c = base(DAEMON, tmp.path(), tmp.path());
            c.args(["install-compat", "show", "--json"]);
            c
        },
        None,
    );
    let dv: serde_json::Value = serde_json::from_slice(&d.stdout).unwrap();
    assert_eq!(dv["tools_commands"], v["tools_commands"]);
}

#[cfg(unix)]
#[path = "loom_tools_slice/workflow.rs"]
mod workflow;

#[cfg(unix)]
#[path = "loom_tools_slice/forge_output.rs"]
mod forge_output;

#[cfg(unix)]
#[path = "support/traced_attempt.rs"]
mod traced_attempt;

#[cfg(unix)]
#[path = "loom_tools_slice/fleet_route.rs"]
mod fleet_route;

// ---- #14519: the shared non-queue writes ----------------------------------

/// A served verb that can reach the forge is gated exactly like a read: with
/// `mode` unset and an inherited gateway variable, the actionable error comes
/// before any write — stdout stays empty, including the `--json` error object
/// `create-issue` would print for a forge failure.
#[test]
fn gated_write_verbs_stop_before_the_write_with_mode_unset() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    for args in [
        &["forge", "comment", "7", "--body", "x"][..],
        &[
            "forge",
            "create-issue",
            "--title",
            "T",
            "--body",
            "B",
            "--json",
        ],
        &["forge", "rerun", "1"],
        &[
            "forge",
            "verdict-labels",
            "7",
            "--repo",
            "acme/widgets",
            "--verdict",
            "approved",
            "--sha",
            "0123456789abcdef0123456789abcdef01234567",
        ],
        &["forge", "doctor-handback", "7", "--expected-head-sha", "a"],
    ] {
        let mut c = base(TOOLS, home.path(), wt.path());
        c.env_remove("LOOM_MODE")
            .env("LOOM_GH_GATEWAY_DIR", gw.path())
            .args(args);
        let o = run(c, None);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("LOOM_GH_GATEWAY_DIR") && err.contains("LOOM_MODE=session"),
            "{args:?}: {err}"
        );
        assert!(o.stdout.is_empty(), "{args:?} wrote before the gate");
    }
}

/// #14519: the local write verbs (`verdict-lock`, `journal-ci-refusal`)
/// touch local state only, so they run with `mode` unset and inherited fleet
/// variables present — no gate, no route, and the daemon reads the same
/// handler (plus its own lock/journal wiring), so nothing changes there.
#[test]
fn local_write_verbs_run_offline_with_mode_unset_and_fleet_variables() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    let locks = tempfile::tempdir().unwrap();
    let journal = home.path().join("pick.jsonl");
    let offline = |argv: &[&str], journal_env: Option<&Path>| {
        let mut c = base(TOOLS, home.path(), wt.path());
        c.env_remove("LOOM_MODE")
            .env("LOOM_GH_GATEWAY_DIR", gw.path())
            .env("LOOM_VERDICT_LOCK_DIR", locks.path());
        match journal_env {
            Some(j) => c.env("LOOM_PICK_JOURNAL", j),
            None => c.env_remove("LOOM_PICK_JOURNAL"),
        };
        c.args(argv);
        run(c, None)
    };

    // `verdict-lock`: acquire takes a per-PR directory; a rival acquire with
    // a zero wait is refused with exit 9 (fail closed); release removes it.
    let lock = locks.path().join("acme_widgets-7");
    let o = offline(
        &[
            "forge",
            "verdict-lock",
            "acquire",
            "7",
            "--repo",
            "acme/widgets",
        ],
        None,
    );
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(lock.is_dir(), "{lock:?} must exist after acquire");
    let rival = {
        let mut c = base(TOOLS, home.path(), wt.path());
        c.env_remove("LOOM_MODE")
            .env("LOOM_GH_GATEWAY_DIR", gw.path())
            .env("LOOM_VERDICT_LOCK_DIR", locks.path())
            .env("LOOM_VERDICT_LOCK_WAIT_SECS", "0")
            .args([
                "forge",
                "verdict-lock",
                "acquire",
                "7",
                "--repo",
                "acme/widgets",
            ]);
        run(c, None)
    };
    assert_eq!(rival.status.code(), Some(9), "{}", String::from_utf8_lossy(&rival.stderr));
    let o = offline(
        &[
            "forge",
            "verdict-lock",
            "release",
            "7",
            "--repo",
            "acme/widgets",
        ],
        None,
    );
    assert_eq!(o.status.code(), Some(0));
    assert!(!lock.exists(), "{lock:?} must be gone after release");

    // `journal-ci-refusal`: a recognized class appends one marker line; an
    // unknown class and an unset journal are no-ops. Exit 0 in every case.
    let o = offline(
        &[
            "forge",
            "journal-ci-refusal",
            "7",
            "--class",
            "ci_red",
            "--head",
            "abc",
        ],
        Some(journal.as_path()),
    );
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let line = std::fs::read_to_string(&journal).unwrap();
    assert!(line.contains("judge:ci-refused") && line.contains("ci_red"), "{line}");

    let unknown = home.path().join("pick2.jsonl");
    let o = offline(
        &["forge", "journal-ci-refusal", "7", "--class", "ci_green"],
        Some(unknown.as_path()),
    );
    assert_eq!(o.status.code(), Some(0));
    assert!(!unknown.exists(), "an unknown class must not journal");

    let o = offline(&["forge", "journal-ci-refusal", "7", "--class", "ci_red"], None);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
}

// ---- #14464: park records and operator decisions --------------------------
//
// Both roots parse the one clap family and run the one in-process handler, so
// these compare the real binaries on stdin/file/argv inputs. `base()` carries
// no forge credential and no `gh` route, which is the point for the offline
// forms: they must not need one.

const DECISION: &str = r#"{"question":"Ship now or wait?","context":"CI is green.","options":[{"id":"a","label":"Ship","why":"wins a week"},{"id":"b","label":"Wait","why":"gives up the week; worst because nothing is gained"}],"recommended":"a"}"#;

const PARKED_BODY: &str =
    "Some report.\n\n<!-- loom:park Blocked by: #5 by=builder at=2026-11-05T12:00:00Z -->\n";

/// `parity` with every `at=<timestamp>` token masked: `retract` stamps "now",
/// and the two runs can straddle a second.
fn parity_masked(args: &[&str], stdin: Option<&str>, cwd: &Path, home: &Path) -> (i32, String) {
    let mask = |o: &Output| {
        String::from_utf8_lossy(&o.stdout)
            .split_inclusive(char::is_whitespace)
            .map(|w| if w.starts_with("at=") { "at=<T> " } else { w })
            .collect::<String>()
    };
    let go = |bin: &str| {
        let mut c = base(bin, home, cwd);
        c.args(args);
        run(c, stdin)
    };
    let (t, d) = (go(TOOLS), go(DAEMON));
    assert_eq!(t.status.code(), d.status.code(), "exit code differs for {args:?}");
    assert_eq!(mask(&t), mask(&d), "stdout differs for {args:?}");
    (t.status.code().unwrap_or(-1), mask(&t))
}

#[test]
fn park_record_offline_forms_match_loom_daemon_with_no_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let (cwd, home) = (tmp.path(), tmp.path());

    let render = parity(
        &[
            "park-record",
            "render",
            "--blocked-by",
            "5,#6",
            "--by",
            "doctor",
            "--at",
            "2026-11-05T12:00:00Z",
            "--reason",
            "waits on CI",
        ],
        None,
        cwd,
        home,
    );
    assert_eq!(render.status.code(), Some(0));
    let rendered = String::from_utf8_lossy(&render.stdout).to_string();
    assert!(rendered.contains("Blocked by: #5") && rendered.contains("#6"), "{rendered}");

    // parse from stdin (omitted path and `-`), from a file, plain and --json.
    let found = parity(&["park-record", "parse"], Some(&rendered), cwd, home);
    assert_eq!(found.status.code(), Some(0));
    parity(&["park-record", "parse", "--file", "-", "--json"], Some(&rendered), cwd, home);
    let f = tmp.path().join("body.md");
    std::fs::write(&f, PARKED_BODY).unwrap();
    let file_out =
        parity(&["park-record", "parse", "--file", f.to_str().unwrap()], None, cwd, home);
    assert_eq!(String::from_utf8_lossy(&file_out.stdout).trim(), "5");
    // No record is exit 1 as data.
    let none = parity(&["park-record", "parse"], Some("no record here\n"), cwd, home);
    assert_eq!(none.status.code(), Some(1));

    // retract --file composes offline from stdin or a path; nothing is written.
    let (code, out) = parity_masked(
        &[
            "park-record",
            "retract",
            "--file",
            "-",
            "--blocked-by",
            "5",
            "--reason",
            "not a gate",
        ],
        Some(PARKED_BODY),
        cwd,
        home,
    );
    assert_eq!(code, 0);
    assert!(out.contains("DRY_RUN=true") && out.contains("Park withdrawn:"), "{out}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), PARKED_BODY);
    // A refusal (blank reason) is exit 1 from both, with nothing composed.
    let (code, _) = parity_masked(
        &[
            "park-record",
            "retract",
            "--file",
            f.to_str().unwrap(),
            "--blocked-by",
            "5",
            "--reason",
            " ",
        ],
        None,
        cwd,
        home,
    );
    assert_eq!(code, 1);

    // Journal-only actions: exit 0, no output, no forge.
    for args in [
        &["park-record", "released", "--pr", "7"][..],
        &[
            "park-record",
            "decision",
            "--pr",
            "7",
            "--outcome",
            "pass",
            "--confidence",
            "0.9",
        ],
    ] {
        let o = parity(args, None, cwd, home);
        assert_eq!(o.status.code(), Some(0), "{args:?}");
        assert!(o.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn operator_decision_offline_forms_match_loom_daemon_with_no_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let (cwd, home) = (tmp.path(), tmp.path());

    let ok = parity(&["operator-decision", "validate", "--input", "-"], Some(DECISION), cwd, home);
    assert_eq!(ok.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ok.stdout).contains("VALID=true"));
    let f = tmp.path().join("d.json");
    std::fs::write(&f, DECISION).unwrap();
    parity(
        &[
            "operator-decision",
            "validate",
            "--input",
            f.to_str().unwrap(),
        ],
        None,
        cwd,
        home,
    );
    // Refusals: contract failure is 1 with reasons on stderr; unreadable is 2.
    let bad = parity(&["operator-decision", "validate", "--input", "-"], Some("{}"), cwd, home);
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("REASON="));
    let missing =
        parity(&["operator-decision", "validate", "--input", "/nonexistent/x"], None, cwd, home);
    assert_eq!(missing.status.code(), Some(2));

    // New-issue preview renders offline: no read, no filing.
    let dry = parity(
        &[
            "operator-decision",
            "apply",
            "--new",
            "--title",
            "T",
            "--input",
            "-",
            "--dry-run",
        ],
        Some(DECISION),
        cwd,
        home,
    );
    assert_eq!(dry.status.code(), Some(0));
    let out = String::from_utf8_lossy(&dry.stdout);
    assert!(
        out.contains("ACTION=create") && out.contains("LABELS_ADD=loom:operator"),
        "{out}"
    );
}

/// #15108: a batch `resolve` refuses under a dispatched sweep before it reads
/// the slate, in both roots, exactly as the single-issue form does.
#[test]
fn operator_decision_resolve_batch_refuses_a_dispatched_run_before_reading() {
    let tmp = tempfile::tempdir().unwrap();
    // A slate that does not exist: exit 5 (not a usage error) proves the
    // dispatch check runs before anything is read.
    let args = [
        "operator-decision",
        "resolve",
        "--from",
        "/nonexistent/slate.txt",
    ];
    let mut outputs = Vec::new();
    for bin in [TOOLS, DAEMON] {
        let mut c = base(bin, tmp.path(), tmp.path());
        c.args(args).env("LOOM_SWEEP_ID", "sweep-x");
        outputs.push(run(c, None));
    }
    for o in &outputs {
        assert_eq!(o.status.code(), Some(5));
        let e = String::from_utf8_lossy(&o.stderr);
        assert!(e.contains("LOOM_SWEEP_ID is set"), "{e}");
    }
}

/// #15108: batch `resolve` usage errors — a malformed slate under
/// `--dry-run`, and mixing `--from` with a positional issue — are exit 2 in
/// both roots, before any forge call.
#[test]
fn operator_decision_resolve_batch_usage_errors_match() {
    let tmp = tempfile::tempdir().unwrap();
    let bad = tmp.path().join("bad.txt");
    std::fs::write(&bad, "not a slate line\n").unwrap();
    let bad_arg = bad.to_str().unwrap();
    let o = parity(
        &[
            "operator-decision",
            "resolve",
            "--from",
            bad_arg,
            "--dry-run",
        ],
        None,
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(o.status.code(), Some(2));
    let e = String::from_utf8_lossy(&o.stderr);
    assert!(e.contains("not owner/repo#issue=option"), "{e}");
    let o = parity(
        &["operator-decision", "resolve", "--from", bad_arg, "7"],
        None,
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(o.status.code(), Some(2));
}

/// #15384: a `--confirmation` run refuses under a dispatched sweep before it
/// reads the attestation, in both roots — the attested path replaces the
/// terminal, never the dispatched-run check.
#[test]
fn operator_decision_confirmation_refuses_a_dispatched_run_before_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let args = [
        "operator-decision",
        "resolve",
        "--confirmation",
        "/nonexistent/att.txt",
    ];
    for bin in [TOOLS, DAEMON] {
        let mut c = base(bin, tmp.path(), tmp.path());
        c.args(args).env("LOOM_SWEEP_ID", "sweep-x");
        let o = run(c, None);
        assert_eq!(o.status.code(), Some(5));
        let e = String::from_utf8_lossy(&o.stderr);
        assert!(e.contains("LOOM_SWEEP_ID is set"), "{e}");
        assert!(!e.contains("No such file"), "{e}");
    }
}

/// #16032: an `--attended-session` run refuses under a dispatched run before
/// it reads the slate, in both roots and on every marker — the session path
/// replaces the terminal, never the dispatched-run check.
#[test]
fn operator_decision_attended_session_refuses_a_dispatched_run_before_reading() {
    let tmp = tempfile::tempdir().unwrap();
    for marker in [
        "LOOM_SWEEP_ID",
        "LOOM_AGENT_SESSION_PID",
        "LOOM_SWEEP_LEASE_RENEW_DISPATCHED",
    ] {
        for bin in [TOOLS, DAEMON] {
            let mut c = base(bin, tmp.path(), tmp.path());
            c.args([
                "operator-decision",
                "resolve",
                "--attended-session",
                "--round",
                "20261126-r21",
                "--question",
                "r21-od1",
                "--from",
                "/nonexistent/slate.txt",
            ])
            .env(marker, "x");
            let o = run(c, None);
            assert_eq!(o.status.code(), Some(5), "{marker} {bin}");
            let e = String::from_utf8_lossy(&o.stderr);
            assert!(e.contains(&format!("{marker} is set")), "{e}");
            assert!(!e.contains("No such file"), "{e}");
        }
    }
}

/// #16032: a missing or unmarkable round is a usage error (2) in both roots,
/// before any forge call.
#[test]
fn operator_decision_attended_session_usage_errors_match() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = parity(
        &[
            "operator-decision",
            "resolve",
            "7",
            "--option",
            "a",
            "--attended-session",
            "--round",
            "r",
        ],
        None,
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(missing.status.code(), Some(2));
    let bad = parity(
        &[
            "operator-decision",
            "resolve",
            "7",
            "--option",
            "a",
            "--attended-session",
            "--round",
            "r21 od1",
            "--question",
            "q",
        ],
        None,
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(bad.status.code(), Some(2));
    let e = String::from_utf8_lossy(&bad.stderr);
    assert!(e.contains("not a valid round id"), "{e}");
}

/// #15384: with no trusted client key configured the attested path is
/// disabled: the terminal path's exit 5, in both roots, before the
/// attestation is read.
#[test]
fn operator_decision_confirmation_without_a_key_is_refused_as_unattended() {
    let tmp = tempfile::tempdir().unwrap();
    let o = parity(
        &[
            "operator-decision",
            "resolve",
            "--confirmation",
            "/nonexistent/att.txt",
        ],
        None,
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(o.status.code(), Some(5));
    let e = String::from_utf8_lossy(&o.stderr);
    assert!(e.contains("no trusted client key is configured"), "{e}");
    assert!(e.contains("operatorDecision.trustedClientKey"), "{e}");
    assert!(e.contains("no terminal"), "{e}");
    assert!(!e.contains("No such file"), "{e}");
}

/// #15384: with a key configured, `--confirmation` reads the file — a missing
/// one is a usage error (2) and a malformed one a refusal (1), in both roots
/// and before any forge call.
#[test]
fn operator_decision_confirmation_with_a_key_reads_the_attestation() {
    let tmp = tempfile::tempdir().unwrap();
    let public = hex::encode(
        ed25519_dalek::SigningKey::from_bytes(&[7; 32])
            .verifying_key()
            .to_bytes(),
    );
    std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
    std::fs::write(
        tmp.path().join(".loom/config.json"),
        format!(
            r#"{{"operatorDecision":{{"trustedClientKey":{{"id":"test-client","publicKey":"ed25519:{public}"}}}}}}"#
        ),
    )
    .unwrap();
    let missing = parity(
        &[
            "operator-decision",
            "resolve",
            "--confirmation",
            "/nonexistent/att.txt",
        ],
        None,
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(missing.status.code(), Some(2));
    let e = String::from_utf8_lossy(&missing.stderr);
    assert!(e.contains("--confirmation /nonexistent/att.txt"), "{e}");
    assert!(!e.contains("no trusted client key"), "{e}");

    let bad = tmp.path().join("att.txt");
    std::fs::write(&bad, "not an attestation\n").unwrap();
    let malformed = parity(
        &[
            "operator-decision",
            "resolve",
            "--confirmation",
            bad.to_str().unwrap(),
        ],
        None,
        tmp.path(),
        tmp.path(),
    );
    assert_eq!(malformed.status.code(), Some(1));
    let e = String::from_utf8_lossy(&malformed.stderr);
    assert!(e.contains("does not parse") && e.contains("nothing was recorded"), "{e}");
}

#[test]
fn operator_decision_resolve_keeps_repository_selection_through_confirmation() {
    use ed25519_dalek::Signer;
    use loom_daemon::operator_decision::attest::{self, Slate};
    use loom_daemon::workspace_registry::WorkspaceRegistry;

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let target = managed_checkout(root, "https://github.com/acme/widgets.git");
    let confirming = root.join("no-origin");
    std::fs::create_dir_all(confirming.join(".loom")).unwrap();
    worktree_fixture_git(root, &confirming, &["init", "-q"]);

    let registry = root.join("workspaces.json");
    let mut workspaces = WorkspaceRegistry::default();
    workspaces.add(&target, None).unwrap();
    workspaces.save(&registry).unwrap();

    let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let public = hex::encode(key.verifying_key().to_bytes());
    std::fs::write(
        confirming.join(".loom/config.json"),
        format!(
            r#"{{"operatorDecision":{{"trustedClientKey":{{"id":"test-client","publicKey":"ed25519:{public}"}}}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("issue.json"),
        serde_json::json!({
            "title": "Ship or wait",
            "body": format!("```decision\n{DECISION}\n```\n"),
            "labels": [{"name": "loom:operator"}]
        })
        .to_string(),
    )
    .unwrap();
    let gh = root.join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
dir=${0%/*}
case "$*" in
  "repo view --json nameWithOwner") echo '{"nameWithOwner":"acme/widgets"}';;
  *installation/repositories*) exit 1;;
  *--jq*.permissions*) echo '{"push":true}';;
  "api repos/acme/widgets/issues/7") cat "$dir/issue.json";;
  "api repos/acme/widgets/issues/7/comments --paginate")
    if [ -f "$dir/comment.json" ]; then
      sed 's/^{/[{"author_association":"OWNER","user":{"login":"fixture"},/;s/}$/}]/' "$dir/comment.json"
    else
      echo '[]'
    fi;;
  "api -X POST repos/acme/widgets/issues/7/comments --input "*)
    cat "$6" > "$dir/comment.json";;
  *) echo "unexpected: $*" >&2; exit 1;;
esac
"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let resolve = |cwd: &Path, args: &[&str]| {
        let mut command = base(TOOLS, root, cwd);
        command
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", root.join("permission-cache"))
            .env("LOOM_WORKSPACES_PATH", &registry)
            .args(["operator-decision", "resolve"])
            .args(args);
        run(command, None)
    };
    let comment = root.join("comment.json");
    let assert_origin_refusal = |out: Output| {
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{err}");
        assert!(err.contains("checkout has no origin remote"), "{err}");
        assert!(!comment.exists());
    };
    assert_origin_refusal(resolve(
        &confirming,
        &[
            "7",
            "--option",
            "a",
            "--attended-session",
            "--round",
            "round-1",
            "--question",
            "q1",
        ],
    ));

    let confirmation = root.join("confirmation.txt");
    let confirm = |slate: &Slate| {
        let document = slate.document();
        let signature = hex::encode(
            key.sign(&attest::signed_message("operator", &document))
                .to_bytes(),
        );
        std::fs::write(
            &confirmation,
            format!(
                "{} v=1 key=test-client nonce={} slate={} response=operator sig={signature} -->\n{document}\n",
                attest::ATTESTATION_MARKER,
                slate.nonce,
                slate.digest()
            ),
        )
        .unwrap();
        resolve(&confirming, &["--confirmation", confirmation.to_str().unwrap()])
    };
    for explicit in [false, true] {
        let mut args = vec!["7", "--option", "a", "--prepare"];
        if explicit {
            args.extend(["--repo", "Acme/Widgets"]);
        }
        let prepared = resolve(&target, &args);
        assert!(prepared.status.success(), "{prepared:?}");
        let stdout = String::from_utf8(prepared.stdout).unwrap();
        let (_, slate_block) = stdout.split_once(attest::SLATE_BEGIN).unwrap();
        let (document, _) = slate_block.split_once(attest::SLATE_END).unwrap();
        let mut slate = Slate::parse(document.trim()).unwrap();
        assert_eq!(slate.items[0].repo_explicit, Some(explicit));
        if explicit {
            WorkspaceRegistry::default().save(&registry).unwrap();
            let out = confirm(&slate);
            assert!(out.status.success(), "{out:?}");
            assert!(comment.exists());
        } else {
            assert_origin_refusal(confirm(&slate));

            // Reissue using the original wire format and verify that a valid
            // older attestation still requires a matching origin.
            slate.items[0].repo_explicit = None;
            let store = attest::NonceStore::at(root.join(".loom/operator-decision-attestations"));
            store
                .issue(
                    |nonce| {
                        slate.nonce = nonce.to_owned();
                        slate.digest()
                    },
                    attest::now_unix(),
                )
                .unwrap();
            assert_origin_refusal(confirm(&slate));
        }
    }
}

/// The online forms need a forge. With none, both roots fail on the first read
/// with the handler's own forge-failure code (4) and nothing is written; an
/// invalid decision is still refused (1) before any forge call.
#[test]
fn online_forms_without_a_forge_fail_identically_and_write_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (cwd, home) = (tmp.path(), tmp.path());
    for (args, stdin, want) in [
        (
            &[
                "park-record",
                "apply",
                "--issue",
                "7",
                "--reason",
                "operator",
                "--repo",
                "acme/widgets",
                "--dry-run",
            ][..],
            None,
            4,
        ),
        (
            &[
                "park-record",
                "retract",
                "--issue",
                "7",
                "--blocked-by",
                "5",
                "--reason",
                "r",
                "--repo",
                "acme/widgets",
            ],
            None,
            4,
        ),
        (
            &[
                "operator-decision",
                "apply",
                "7",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
            ],
            Some(DECISION),
            4,
        ),
        (
            &[
                "operator-decision",
                "apply",
                "7",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
            ],
            Some("{}"),
            1,
        ),
        (
            &[
                "operator-decision",
                "resolve",
                "7",
                "--option",
                "a",
                "--dry-run",
                "--repo",
                "acme/widgets",
            ],
            None,
            4,
        ),
    ] {
        let o = parity(args, stdin, cwd, home);
        assert_eq!(o.status.code(), Some(want), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(
            !String::from_utf8_lossy(&o.stdout).contains("APPLIED=true"),
            "{args:?} must not report a write"
        );
    }
}

/// A recording of an operator resolution is attended-only: stdin is not a
/// terminal here, so both roots refuse with exit 5 before any forge read, and
/// the tools root does not turn that into a mode error first.
#[test]
fn unattended_resolve_is_refused_with_exit_5_even_with_mode_unset() {
    let tmp = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    let args = [
        "operator-decision",
        "resolve",
        "7",
        "--option",
        "a",
        "--repo",
        "acme/widgets",
    ];
    let d = {
        let mut c = base(DAEMON, tmp.path(), tmp.path());
        c.args(args);
        run(c, None)
    };
    let t = {
        let mut c = base(TOOLS, tmp.path(), tmp.path());
        c.env_remove("LOOM_MODE")
            .env("LOOM_GH_GATEWAY_DIR", gw.path())
            .args(args);
        run(c, None)
    };
    assert_eq!(d.status.code(), Some(5), "{}", String::from_utf8_lossy(&d.stderr));
    assert_eq!(t.status.code(), Some(5), "{}", String::from_utf8_lossy(&t.stderr));
    assert!(String::from_utf8_lossy(&t.stderr).contains("attended"));
}

/// Mode is resolved from the parsed invocation (design §10.3): a form that
/// reaches the forge with `mode` unset and a leaked fleet route is the
/// actionable error before any read or write; an offline form is not gated.
#[test]
fn mode_gate_follows_the_invocation_not_the_verb() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    let gated = |args: &[&str], stdin: Option<&str>| {
        let mut c = base(TOOLS, home.path(), wt.path());
        c.env_remove("LOOM_MODE")
            .env("LOOM_GH_GATEWAY_DIR", gw.path())
            .args(args);
        run(c, stdin)
    };
    for (args, stdin) in [
        (
            vec![
                "park-record",
                "apply",
                "--issue",
                "7",
                "--reason",
                "x",
                "--repo",
                "a/b",
            ],
            None,
        ),
        (
            vec![
                "park-record",
                "retract",
                "--issue",
                "7",
                "--blocked-by",
                "5",
                "--reason",
                "r",
            ],
            None,
        ),
        (vec!["operator-decision", "apply", "7", "--input", "-"], Some(DECISION)),
        (
            vec![
                "operator-decision",
                "apply",
                "--new",
                "--title",
                "T",
                "--input",
                "-",
            ],
            Some(DECISION),
        ),
        (
            vec![
                "operator-decision",
                "resolve",
                "7",
                "--option",
                "a",
                "--dry-run",
            ],
            None,
        ),
    ] {
        let o = gated(&args, stdin);
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("LOOM_GH_GATEWAY_DIR") && err.contains("LOOM_MODE=session"),
            "{err}"
        );
        assert!(o.stdout.is_empty(), "{args:?}");
    }
    for (args, stdin, want) in [
        (vec!["park-record", "render", "--at", "2026-11-05T12:00:00Z"], None, 0),
        (vec!["park-record", "parse"], Some("x"), 1),
        (vec!["park-record", "released", "--pr", "7"], None, 0),
        (vec!["operator-decision", "validate", "--input", "-"], Some(DECISION), 0),
        (
            vec![
                "operator-decision",
                "apply",
                "--new",
                "--title",
                "T",
                "--input",
                "-",
                "--dry-run",
            ],
            Some(DECISION),
            0,
        ),
    ] {
        let o = gated(&args, stdin);
        assert_eq!(o.status.code(), Some(want), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }
}

/// A recording `gh`: appends each argv to `gh.log` and answers an issue read
/// with a parked body, anything else with `{}`. Returns the directory holding
/// the `gh` shim (to put first on `PATH`) and the log path.
fn recording_gh(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = dir.join("gh.log");
    let issue = dir.join("issue.json");
    let json = serde_json::json!({
        "body": PARKED_BODY,
        "labels": [{ "name": "loom:building" }],
        "state": "open",
    });
    std::fs::write(&issue, json.to_string()).unwrap();
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\ncase \"$*\" in\n  \
         *issues/7|*pulls/7) cat '{}';;\n  \
         'api repos/acme/widgets/issues/7/comments --paginate') cat '{}';;\n  \
         *) echo '{{}}';;\nesac\n",
        log.display(),
        issue.display(),
        dir.join("comments.json").display()
    );
    let gh = bin.join("gh");
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

#[test]
fn decision_apply_reads_trusted_comments_across_pages_and_refuses_a_broken_page() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (shim, _) = recording_gh(dir);
    std::fs::write(dir.join("issue.json"), r#"{"comments":3}"#).unwrap();
    let trusted = serde_json::json!({
        "user": {"login": "maintainer", "type": "User"}, "author_association": "OWNER",
        "body": "<!-- loom:premise-check exists=yes deliberate=yes reversal=yes verdict=operator-decision -->"
    });
    let untrusted = serde_json::json!({
        "user": {"login": "visitor", "type": "User"}, "author_association": "NONE",
        "body": "<!-- loom:premise-check exists=yes deliberate=no reversal=no verdict=clear -->"
    });
    let apply = || {
        shim_run(
            TOOLS,
            dir,
            dir,
            &shim,
            &[
                "operator-decision",
                "apply",
                "7",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
                "--dry-run",
            ],
            Some(DECISION),
        )
    };
    let listing = dir.join("comments.json");
    std::fs::write(&listing, format!("[{untrusted}]\n[{trusted},{untrusted}]")).unwrap();
    let result = apply();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    assert!(
        body_from_dry_run(&String::from_utf8_lossy(&result.stdout)).contains(r#""reversal": true"#)
    );

    std::fs::write(&listing, format!("[{trusted}]\n[")).unwrap();
    let result = apply();
    assert_eq!(result.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&result.stderr).contains("could not read the premise record"));
    assert!(result.stdout.is_empty());
}

/// A recording `gh` for the unverifiable case (#14621): the installation
/// listing fails (exit 1, so the W8 snapshot answers Unavailable) and every
/// other call is answered with `{}` — the per-repo probe reads the all-false
/// `none` role an App installation token is served everywhere, which is no
/// verdict, so the credential cannot be verified and the caller must fail
/// closed. Every argv lands in the returned log.
fn unverifiable_gh(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = dir.join("gh.log");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\ncase \"$*\" in\n  \
         *installation/repositories*) echo 'gh: listing unavailable' >&2; exit 1;;\n  \
         *) echo '{{}}';;\nesac\n",
        log.display()
    );
    let gh = bin.join("gh");
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

/// An unmanaged target (#9548) is read but never written, on every online form
/// that can mutate, including the nested filing of `apply --new`: the write
/// scope is checked before `create-issue.sh` runs, so a denied target gets no
/// duplicate scan, no filing lock and no forge write. Asserted on the recorded
/// `gh` argv, not on the exit code alone.
///
/// #14621 extends the table with the #14519 write verbs (`forge comment`,
/// `verdict-labels`, `verdict-reconcile`, `doctor-handback`, `rerun`,
/// `create-issue` from the tools root, and `auto-merge`/`disable-auto-merge`).
/// Their vet runs before any forge call (`read` is false), and the refusal
/// exit is each entry point's own: the central forge
/// gate and `create-issue` exit 1, `rerun` exits 3 with its sentinel on
/// stdout — only `park-record`/`operator-decision` exit 4. The no-`--repo`
/// auto-merge verbs run from a remoteless directory, so their target is
/// unresolved: rule 1's NoTarget refusal (a rule-2 "unmanaged origin" denial
/// is not producible for them — with an empty workspace registry
/// `effective_roots` falls back to the checkout itself, which makes any
/// checkout whose origin matches the resolved target managed; their
/// credential-unverifiable refusal is the sibling test below).
#[test]
fn a_denied_target_is_read_but_never_written_on_any_online_form() {
    let tmp = tempfile::tempdir().unwrap();
    let (shim, log) = recording_gh(tmp.path());
    let path = format!("{}:/usr/bin:/bin", shim.display());
    for (args, stdin, want, read, cwd) in [
        (
            vec![
                "park-record",
                "apply",
                "--issue",
                "7",
                "--reason",
                "operator",
                "--repo",
                "acme/widgets",
                "--remove-label",
                "loom:building",
            ],
            None,
            4,
            true,
            tmp.path(),
        ),
        (
            vec![
                "park-record",
                "retract",
                "--issue",
                "7",
                "--blocked-by",
                "5",
                "--reason",
                "r",
                "--repo",
                "acme/widgets",
            ],
            None,
            4,
            true,
            tmp.path(),
        ),
        (
            vec![
                "operator-decision",
                "apply",
                "7",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
            ],
            Some(DECISION),
            4,
            true,
            tmp.path(),
        ),
        (
            vec![
                "operator-decision",
                "apply",
                "--new",
                "--title",
                "Ship or wait",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
            ],
            Some(DECISION),
            4,
            false,
            tmp.path(),
        ),
        // #14621: the #14519 write verbs, from the tools root, against a
        // denied explicit target.
        (
            vec![
                "forge",
                "comment",
                "7",
                "--body",
                "x",
                "--repo",
                "acme/widgets",
            ],
            None,
            1,
            false,
            tmp.path(),
        ),
        (
            vec![
                "forge",
                "verdict-labels",
                "7",
                "--repo",
                "acme/widgets",
                "--verdict",
                "approved",
                "--sha",
                "0123456789abcdef0123456789abcdef01234567",
            ],
            None,
            1,
            false,
            tmp.path(),
        ),
        (
            vec![
                "forge",
                "verdict-reconcile",
                "7",
                "--repo",
                "acme/widgets",
                "--verdict",
                "approved",
                "--sha",
                "a",
            ],
            None,
            1,
            false,
            tmp.path(),
        ),
        (
            vec![
                "forge",
                "doctor-handback",
                "7",
                "--expected-head-sha",
                "a",
                "--repo",
                "acme/widgets",
            ],
            None,
            1,
            false,
            tmp.path(),
        ),
        (
            vec!["forge", "rerun", "12345", "--repo", "acme/widgets"],
            None,
            3,
            false,
            tmp.path(),
        ),
        (
            vec![
                "forge",
                "create-issue",
                "--title",
                "T",
                "--body",
                "B",
                "--repo",
                "acme/widgets",
            ],
            None,
            1,
            false,
            tmp.path(),
        ),
        // No `--repo` and no git remote: the target cannot be resolved, so
        // rule 1's NoTarget refusal fires before any handler or probe.
        (vec!["forge", "auto-merge", "7"], None, 1, false, tmp.path()),
        (vec!["forge", "disable-auto-merge", "7"], None, 1, false, tmp.path()),
    ] {
        std::fs::write(&log, "").unwrap();
        let mut c = base(TOOLS, tmp.path(), cwd);
        c.env("PATH", &path).args(&args);
        let o = run(c, stdin);
        let err = String::from_utf8_lossy(&o.stderr);
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(want), "{args:?}: {err}{out}");
        let rerun = args.starts_with(&["forge", "rerun"]);
        if rerun {
            assert!(
                out.split_once('\n').is_some_and(|(line, rest)| {
                    line.starts_with("LOOM-RERUN-ERROR ")
                        && line.contains("#9548")
                        && rest.is_empty()
                }),
                "{args:?} must print exactly one write-scope rerun error: {out:?}"
            );
        } else {
            assert!(
                err.contains("#9548"),
                "{args:?} must name the write-scope refusal on stderr: {err}"
            );
        }
        let calls = std::fs::read_to_string(&log).unwrap();
        if args.starts_with(&["operator-decision", "apply"]) {
            assert!(err.contains("not a repository this installation manages"), "{args:?}: {err}");
        }
        if args[0] == "forge" {
            assert!(calls.is_empty(), "{args:?} made a forge call before the refusal:\n{calls}");
            if !rerun {
                assert!(o.stdout.is_empty(), "{args:?} must refuse with empty stdout: {out:?}");
            }
            continue;
        }
        if read {
            assert!(
                calls
                    .lines()
                    .any(|call| call == "api repos/acme/widgets/issues/7"),
                "{args:?} did not read the denied issue before the write was refused:\n{calls}"
            );
        }
        for mutation in ["-X", "--input", "issue create", "issue edit"] {
            assert!(
                !calls.contains(mutation),
                "{args:?} issued a forge mutation ({mutation}):\n{calls}"
            );
        }
        assert!(!out.contains("APPLIED=true"), "{args:?} must not report a write: {out}");
    }
}

/// A *managed* target whose credential cannot be verified is still refused,
/// with the probe's own reads the only `gh` traffic (rule 2 passes, rule 3
/// fails closed, #14621). The installation listing is unavailable and the
/// per-repo role is the all-false `none` an App token is served, so the
/// verdict is Unverifiable — distinct from the unmanaged refusals of the
/// table above. Covered for one `write_target` verb (`comment`), one
/// in-handler verb (`create-issue`), and the no-`--repo` auto-merge pair
/// (their target resolves to the checkout's managed origin; this is the only
/// producible refusal for them beyond NoTarget, see the table above), from
/// the tools root. Each case gets a fresh home and cache dirs (via
/// `shim_run`) so the probe's one-minute Unknown cache, the snapshot failure
/// backoff, and the host-global write-scope cache cannot answer a case
/// without `gh`.
#[test]
fn an_unverifiable_managed_target_is_refused_without_a_write() {
    for args in [
        &[
            "forge",
            "comment",
            "7",
            "--body",
            "x",
            "--repo",
            "acme/widgets",
        ][..],
        &[
            "forge",
            "create-issue",
            "--title",
            "T",
            "--body",
            "B",
            "--repo",
            "acme/widgets",
        ][..],
        &["forge", "auto-merge", "7"][..],
        &["forge", "disable-auto-merge", "7"][..],
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (shim, log) = unverifiable_gh(tmp.path());
        let checkout = managed_checkout(tmp.path(), "https://github.com/acme/widgets.git");
        let o = shim_run(TOOLS, tmp.path(), &checkout, &shim, args, None);
        let err = String::from_utf8_lossy(&o.stderr);
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {err}{out}");
        assert!(
            err.contains("#9548"),
            "{args:?} must name the write-scope refusal: {err} | {out}"
        );
        assert!(
            err.contains("could not verify"),
            "{args:?} must refuse as unverifiable, not unmanaged: {err}"
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls,
            concat!(
                "api --include installation/repositories?per_page=100&page=1\n",
                "api repos/acme/widgets --jq .permissions // {}\n",
            ),
            "{args:?} must only make the two credential reads"
        );
        assert!(o.stdout.is_empty(), "{args:?} must refuse with empty stdout: {out:?}");
    }
}

/// A git checkout whose `origin` remote is `origin_url`, carrying a `.loom/`
/// directory, so the write scope answers "managed" for that origin's
/// `owner/repo` (rule 2 of #9548) and the explicit target is the checkout's
/// own origin (rule 1). No commit is needed: remote detection reads
/// `.git/config`.
fn managed_checkout(dir: &Path, origin_url: &str) -> std::path::PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".loom")).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(&repo)
            .output()
            .unwrap()
            .status
            .success(),
        "git init failed"
    );
    assert!(
        Command::new("git")
            .args(["remote", "add", "origin", origin_url])
            .current_dir(&repo)
            .output()
            .unwrap()
            .status
            .success(),
        "git remote add failed"
    );
    repo
}

/// A recording `gh` that answers the write-scope probe as WRITE for
/// `acme/widgets`: the W8 installation listing is unavailable (exit 1), so the
/// per-repo `permissions` read decides, and it names `push`. Issue 7's state
/// is served from `issue_body`; a nested `gh issue create` is answered with a
/// fixed URL. Every successful write echoes `{}`; every argv line lands in the
/// returned log. When `fail_flag` names an existing file, every `-X PATCH`
/// fails (exit 1): the failed-body-write ordering fixture.
fn recording_gh_allowed(
    dir: &Path,
    issue_body: &str,
    fail_flag: Option<&Path>,
) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = dir.join("gh.log");
    let issue = dir.join("issue.json");
    let json = serde_json::json!({
        "body": issue_body,
        "labels": [{ "name": "loom:building" }],
        "state": "open",
    });
    std::fs::write(&issue, json.to_string()).unwrap();
    let fail = match fail_flag {
        Some(f) => format!(
            "if [ -f '{}' ] && printf '%s' \"$*\" | grep -q -- '-X PATCH'; then\n\
             echo 'PATCH failed' >&2\n exit 1\nfi\n",
            f.display()
        ),
        None => String::new(),
    };
    // The argv is logged BEFORE the fail check, so a failed write is still
    // recorded — the ordering asserts read that recording.
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\n{fail}case \"$*\" in\n  \
         *--jq*.permissions*) echo '{{\"admin\":true,\"maintain\":true,\"push\":true,\"triage\":true,\"pull\":true}}';;\n  \
         *installation/repositories*) exit 1;;\n  \
         *repos/acme/widgets/issues/7*) cat '{}';;\n  \
         *issue\\ create*) echo 'https://github.com/acme/widgets/issues/12';;\n  \
         *) echo '{{}}';;\nesac\n",
        log.display(),
        issue.display()
    );
    let gh = bin.join("gh");
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

/// Run one binary against the allowed-target fixture: the recorded shim on
/// `PATH`, session mode, and per-run snapshot/verdict cache dirs — both
/// caches otherwise land in host-global directories shared by every test and
/// run, which would make the write-scope probe's gh calls invisible (a warm
/// cache answers without gh). `tag` keeps runs independent.
fn shim_run(
    bin: &str,
    home: &Path,
    cwd: &Path,
    shim: &Path,
    args: &[&str],
    stdin: Option<&str>,
) -> Output {
    let mut c = base(bin, home, cwd);
    c.env("PATH", format!("{}:/usr/bin:/bin", shim.display()))
        .env("LOOM_LISTING_CACHE_DIR", listing_cache_dir(home, bin))
        .env("LOOM_WRITE_SCOPE_CACHE_DIR", listing_cache_dir(home, bin))
        .args(args);
    run(c, stdin)
}

/// A per-run listing-cache dir under `home`, named by `tag`.
fn listing_cache_dir(home: &Path, tag: &str) -> std::path::PathBuf {
    home.join(format!("listing-cache-{tag}"))
}

/// The composed body a dry-run reports, between its `BODY<<EOF` / `EOF`
/// markers: the handler's own rendering, used to stage a fixture whose next
/// real apply is a no-op.
fn body_from_dry_run(stdout: &str) -> String {
    let start = stdout
        .find("BODY<<EOF\n")
        .expect("dry-run prints BODY<<EOF")
        + "BODY<<EOF\n".len();
    let rest = &stdout[start..];
    // The marker is "\nEOF": its leading newline is the composed body's own
    // final newline, and staging must keep it byte-identical.
    let end = rest.find("\nEOF").expect("dry-run closes EOF");
    rest[..=end].to_string()
}

/// The `issue.json` fixture payload the shim serves for issue 7, from a body.
fn parked_issue(body: &str) -> String {
    serde_json::json!({
        "body": body,
        "labels": [{ "name": "loom:building" }],
        "state": "open",
    })
    .to_string()
}

/// Assert the recorded argv carried a fresh read before any mutation, and the
/// mutations in the contract order (`-X PATCH` body, then label POST, then
/// label DELETE, each optional by marker).
fn assert_write_order(log: &Path, expect_patch: bool, expect_post: bool, expect_delete: bool) {
    let calls = std::fs::read_to_string(log).unwrap();
    let idx = |needle: &str| calls.lines().position(|l| l.contains(needle));
    let view = idx("api repos/acme/widgets/issues/7");
    let patch = idx("-X PATCH");
    let post = idx("-X POST");
    let delete = idx("-X DELETE");
    let first_mutation = [patch, post, delete].into_iter().flatten().min();
    assert!(
        matches!((view, first_mutation), (Some(v), Some(m)) if v < m),
        "the fresh read must come before any mutation:\n{calls}"
    );
    if let (Some(p), Some(q)) = (patch, post) {
        assert!(p < q, "body must be written before labels are applied:\n{calls}");
    }
    if let (Some(q), Some(d)) = (post, delete) {
        assert!(q < d, "label removal must follow the label add:\n{calls}");
    }
    assert_eq!(patch.is_some(), expect_patch, "PATCH presence:\n{calls}");
    assert_eq!(post.is_some(), expect_post, "POST presence:\n{calls}");
    assert_eq!(delete.is_some(), expect_delete, "DELETE presence:\n{calls}");
}

/// An allowed target (all three #9548 rules pass against the fixture) IS
/// written by both binaries, in the contract order: fresh read, body, label
/// add, label remove. `operator-decision apply` and `park-record retract` in
/// the same vein; a repeat that changes nothing writes nothing.
#[test]
fn an_allowed_target_is_written_in_order_by_both_binaries() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = managed_checkout(tmp.path(), "git@github.com:acme/widgets.git");
    let (shim, log) = recording_gh_allowed(tmp.path(), "hello world", None);
    let park_args = [
        "park-record",
        "apply",
        "--issue",
        "7",
        "--reason",
        "operator",
        "--by",
        "builder",
        "--repo",
        "acme/widgets",
        "--remove-label",
        "loom:building",
    ];
    let mut park_outs: Vec<String> = Vec::new();
    for bin in [TOOLS, DAEMON] {
        let _ = std::fs::remove_file(&log);
        let o = shim_run(bin, tmp.path(), &cwd, &shim, &park_args, None);
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{bin}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(out.contains("APPLIED=true"), "{bin}: {out}");
        assert!(out.contains("BODY_CHANGED=true"), "{bin}: {out}");
        assert!(out.contains("LABELS_ADD=loom:blocked"), "{bin}: {out}");
        assert!(out.contains("LABELS_REMOVE=loom:building"), "{bin}: {out}");
        assert_write_order(&log, true, true, true);
        park_outs.push(out.to_string());
    }
    // The daemon handler prints the same APPLIED block (parity on the write).
    // Both outputs come from the isolated `shim_run` runs above: a third,
    // unisolated daemon run would write host-global cache entries.
    assert_eq!(park_outs.len(), 2, "one park apply per binary");
    assert_eq!(park_outs[0].trim_end(), park_outs[1].trim_end(), "park apply stdout differs");

    // operator-decision apply on the same issue: body first, then the
    // loom:operator label; no removal (nothing to remove).
    let decide = [
        "operator-decision",
        "apply",
        "7",
        "--input",
        "-",
        "--repo",
        "acme/widgets",
    ];
    let decide_dd = [
        "operator-decision",
        "apply",
        "7",
        "--input",
        "-",
        "--repo",
        "acme/widgets",
        "--dry-run",
    ];
    for bin in [TOOLS, DAEMON] {
        let _ = std::fs::remove_file(&log);
        let o = shim_run(bin, tmp.path(), &cwd, &shim, &decide, Some(DECISION));
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{bin}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(out.contains("APPLIED=true"), "{bin}: {out}");
        assert!(out.contains("LABELS_ADD=loom:operator"), "{bin}: {out}");
        assert_write_order(&log, true, true, false);
    }

    // A repeat that changes nothing writes nothing: stage the issue with the
    // handler's own composed body (from a --dry-run) and the decision label
    // already on, so the next apply recomposes the identical body and finds
    // nothing to add or remove: one read, zero mutations.
    let dry = shim_run(DAEMON, tmp.path(), &cwd, &shim, &decide_dd, Some(DECISION));
    let composed = body_from_dry_run(&String::from_utf8_lossy(&dry.stdout));
    std::fs::write(
        tmp.path().join("issue.json"),
        serde_json::json!({
            "body": composed,
            "labels": [{ "name": "loom:operator" }],
            "state": "open",
        })
        .to_string(),
    )
    .unwrap();
    let _ = std::fs::remove_file(&log);
    let o = shim_run(DAEMON, tmp.path(), &cwd, &shim, &decide, Some(DECISION));
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(out.contains("APPLIED=true"), "{out}");
    assert!(out.contains("BODY_CHANGED=false"), "{out}");
    assert!(out.contains("LABELS_ADD=\n"), "{out}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("-X"), "a no-op repeat must not mutate:\n{calls}");

    // park-record retract: the body edit only — no label POST or DELETE. A
    // repeat against the already-retracted body (composed offline through the
    // same handler) is exit 0 and writes nothing.
    std::fs::write(tmp.path().join("issue.json"), parked_issue(PARKED_BODY)).unwrap();
    let retract = [
        "park-record",
        "retract",
        "--issue",
        "7",
        "--blocked-by",
        "5",
        "--reason",
        "unblocked",
        "--repo",
        "acme/widgets",
    ];
    for bin in [TOOLS, DAEMON] {
        let _ = std::fs::remove_file(&log);
        let o = shim_run(bin, tmp.path(), &cwd, &shim, &retract, None);
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{bin}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(out.contains("APPLIED=true"), "{bin}: {out}");
        assert!(out.contains("BODY_CHANGED=true"), "{bin}: {out}");
        assert_write_order(&log, true, false, false);
    }
    let off = shim_run(
        DAEMON,
        tmp.path(),
        &cwd,
        &shim,
        &[
            "park-record",
            "retract",
            "--file",
            "-",
            "--blocked-by",
            "5",
            "--reason",
            "unblocked",
        ],
        Some(PARKED_BODY),
    );
    let retracted = body_from_dry_run(&String::from_utf8_lossy(&off.stdout));
    std::fs::write(tmp.path().join("issue.json"), parked_issue(&retracted)).unwrap();
    let _ = std::fs::remove_file(&log);
    let o = shim_run(DAEMON, tmp.path(), &cwd, &shim, &retract, None);
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(out.contains("BODY_CHANGED=false"), "{out}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("-X"), "an idempotent retract must not mutate:\n{calls}");
}

/// Session mode with a leaked fleet route (`LOOM_GH_GATEWAY_DIR` /
/// `LOOM_GH_READER_ROOT` set, as a parent fleet session exports them) still
/// writes: the mode note names the ignored variables on stderr and the
/// recorded local `gh` — the session's own credential — carries the read and
/// the write. This is the explicit-local-mode routing receipt of #14464.
#[test]
fn session_mode_with_inherited_fleet_variables_writes_through_the_local_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = managed_checkout(tmp.path(), "git@github.com:acme/widgets.git");
    let (shim, log) = recording_gh_allowed(tmp.path(), "hello world", None);
    let run = |bin: &str, args: &[&str], stdin: Option<&str>| {
        let mut c = base(bin, tmp.path(), &cwd);
        c.env("PATH", format!("{}:/usr/bin:/bin", shim.display()))
            .env("LOOM_LISTING_CACHE_DIR", listing_cache_dir(tmp.path(), bin))
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", listing_cache_dir(tmp.path(), bin))
            .env("LOOM_GH_GATEWAY_DIR", tmp.path().join("gateway"))
            .env("LOOM_GH_READER_ROOT", tmp.path())
            .args(args);
        run(c, stdin)
    };
    for (args, stdin) in [
        (
            vec![
                "park-record",
                "apply",
                "--issue",
                "7",
                "--reason",
                "operator",
                "--repo",
                "acme/widgets",
            ],
            None,
        ),
        (
            vec![
                "operator-decision",
                "apply",
                "7",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
            ],
            Some(DECISION),
        ),
    ] {
        let _ = std::fs::remove_file(&log);
        let o = run(TOOLS, &args, stdin);
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {err}");
        assert!(
            err.contains("ignoring inherited LOOM_GH_GATEWAY_DIR and LOOM_GH_READER_ROOT")
                && err.contains("mode is \"session\" from LOOM_MODE"),
            "{args:?} must ignore the leaked fleet route, not error or adopt it:\n{err}"
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains("APPLIED=true"), "{args:?}: {out}");
        assert_write_order(&log, true, true, false);
    }
}

/// Publish a fake fleet gateway the way the daemon does: the base and the
/// owner profile are private directories (0700), `gh-ok` and `hosts.yml` are
/// private files (0600), and the marker names `gh` canonically. The router's
/// trust checks reject group/other-writable paths, so relying on the ambient
/// umask makes the fixture pass under 0022 and shed under 0002. Chmod each
/// path explicitly instead of touching the process-wide umask.
fn publish_fake_gateway(gateway: &Path, owner: &str, gh: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let private = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let profile = gateway.join(owner);
    std::fs::create_dir_all(&profile).unwrap();
    private(gateway, 0o700);
    private(&profile, 0o700);
    let marker = gateway.join("gh-ok");
    std::fs::write(&marker, gh.canonicalize().unwrap().as_os_str().as_encoded_bytes()).unwrap();
    private(&marker, 0o600);
    let hosts = profile.join("hosts.yml");
    std::fs::write(&hosts, "github.com: {}\n").unwrap();
    private(&hosts, 0o600);
}

/// A fleet-mode park and decision route (#14464). Reads are answered from
/// `state`, and only through the published gateway's reader; every other use
/// of `gh` is the local writer, whose argv lands in `local_log` and is never
/// expected. The checkout's origin is the repository under test.
struct FleetRoute {
    home: std::path::PathBuf,
    cwd: std::path::PathBuf,
    gateway: std::path::PathBuf,
    reader: std::path::PathBuf,
    gh: std::path::PathBuf,
    /// The served issue: what the reader answers and a broker edit rewrites.
    state: std::path::PathBuf,
    /// Every argv line the reader's `gh` received.
    reader_log: std::path::PathBuf,
    /// Every argv line the local writer's `gh` received.
    local_log: std::path::PathBuf,
}

impl FleetRoute {
    fn new(tmp: &Path, body: &str) -> Self {
        let cwd = managed_checkout(tmp, "git@github.com:acme/widgets.git");
        let (shim, local_log) = recording_gh_allowed(tmp, body, None);
        let gh = shim.join("gh");
        let gateway = tmp.join("gateway/.loom/gh-config-gateway");
        let reader = gateway.join("acme");
        publish_fake_gateway(&gateway, "acme", &gh);
        let state = tmp.join("issue.json");
        let reader_log = tmp.join("reader.log");

        // Record routed reads separately from every command using the local
        // writer, including failed attempts. The permission fixture grants push.
        let writer_gh = shim.join("local-gh");
        std::fs::rename(&gh, &writer_gh).unwrap();
        std::fs::write(
            &gh,
            r#"#!/bin/sh
set -eu
if [ "${GH_CONFIG_DIR:-}" = "$FLEET_READER" ]; then
    echo "$@" >> "$READER_LOG"
    case "$*" in
        'api repos/acme/widgets/issues/7'|'api repos/{owner}/{repo}/issues/7') ;;
        *) echo 'gh: unexpected reader call' >&2; exit 1;;
    esac
    if [ -f "$FLEET_READER/unavailable" ]; then
        echo 'gh: Service Unavailable (HTTP 503)' >&2
        exit 1
    fi
    cat "$ISSUE_STATE"
    exit 0
fi
if [ "${2:-}" = -X ] && [ "${3:-}" = PATCH ]; then
    cp "$6" "$ISSUE_STATE"
fi
exec "$LOCAL_GH" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::metadata(&writer_gh).unwrap().permissions())
            .unwrap();
        Self {
            home: tmp.to_path_buf(),
            cwd,
            gateway,
            reader,
            gh,
            state,
            reader_log,
            local_log,
        }
    }

    /// Rewrite the served issue's body and labels.
    fn serve(&self, body: &str, labels: &[&str]) {
        std::fs::write(
            &self.state,
            serde_json::json!({
                "body": body,
                "labels": labels.iter().map(|l| serde_json::json!({ "name": l })).collect::<Vec<_>>(),
                "state": "open",
            })
            .to_string(),
        )
        .unwrap();
    }

    /// Make the served number a PR, or an issue again. The reader answers
    /// both from the same `state` (GitHub's `issues/N` does too); only the
    /// broker tells them apart, and refuses a PR.
    fn serve_pr(&self, pr: bool) {
        let flag = self.state.with_extension("pr");
        if pr {
            std::fs::write(&flag, "").unwrap();
        } else {
            let _ = std::fs::remove_file(&flag);
        }
    }

    fn invoke(&self, args: &[&str], stdin: Option<&str>, env: &[(&str, &str)]) -> Output {
        let mut c = base(TOOLS, &self.home, &self.cwd);
        c.env("LOOM_MODE", "fleet")
            .env("LOOM_GH_BIN", &self.gh)
            .env("PATH", format!("{}:/usr/bin:/bin", self.gh.parent().unwrap().display()))
            .env("LOOM_GH_GATEWAY_DIR", &self.gateway)
            .env("LOCAL_GH", self.gh.parent().unwrap().join("local-gh"))
            .env("FLEET_READER", &self.reader)
            .env("READER_LOG", &self.reader_log)
            .env("ISSUE_STATE", &self.state)
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", self.home.join("scope"))
            .env("LOOM_LISTING_CACHE_DIR", self.home.join("listing"))
            .envs(env.iter().copied())
            .args(args);
        run(c, stdin)
    }

    /// The environment a fleet host carries for the broker (#14465's names).
    fn broker_env(&self, broker: &fleet_route::BrokerFake) -> Vec<(&'static str, String)> {
        vec![
            ("GITHUB_WRITE_BROKER_URL", broker.url.clone()),
            ("FLEET_ROLES_GITHUB_WRITE_KEY", "test-key-1".to_owned()),
        ]
    }

    fn served(&self) -> (String, Vec<String>) {
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&self.state).unwrap()).unwrap();
        (
            v["body"].as_str().unwrap().to_owned(),
            v["labels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["name"].as_str().unwrap().to_owned())
                .collect(),
        )
    }

    /// Nothing reached a `gh` credential as a write: the reader saw reads of
    /// issue 7 only, and the local writer saw nothing at all.
    fn assert_no_local_write(&self) {
        let reads = std::fs::read_to_string(&self.reader_log).unwrap_or_default();
        for line in reads.lines().filter(|l| !l.is_empty()) {
            assert!(
                matches!(
                    line,
                    "api repos/acme/widgets/issues/7" | "api repos/{owner}/{repo}/issues/7"
                ),
                "a gh credential received a write or a stray call: {line}"
            );
        }
        assert!(
            !self.local_log.exists(),
            "ambient gh received {:?}",
            std::fs::read_to_string(&self.local_log)
        );
    }
}

/// The text of an issue body outside every park and decision marker: park
/// records (live or demoted to a code span), their withdrawal audit lines,
/// the managed decision section, and the heading a decision files the prior
/// body under. Two bodies with the same text here differ only in markers.
fn unrelated_text(body: &str) -> String {
    let mut out = Vec::new();
    let mut in_section = false;
    for line in body.lines() {
        let t = line.trim();
        if t == "<!-- loom:operator-decision:start -->" {
            in_section = true;
        }
        if !in_section
            && !t.starts_with("## Original report")
            && !t.starts_with("Park withdrawn:")
            && !t.trim_start_matches('`').starts_with("<!-- loom:park ")
        {
            out.push(t);
        }
        if t == "<!-- loom:operator-decision:end -->" {
            in_section = false;
        }
    }
    out.into_iter()
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The broker's one error shape (2am#9336): `{error, detail, status,
/// request_id}`, as the scripted broker answers a refusal before any write.
fn broker_refusal(status: u16, code: &str, detail: &str) -> (u16, String) {
    (
        status,
        serde_json::json!({
            "error": code,
            "detail": detail,
            "status": status,
            "request_id": "7d0e9f5a-1446-4000-8000-000000000001",
        })
        .to_string(),
    )
}

/// The scripted broker's `apply_marker_edit` (#14464), checking what the
/// scoped operation checks before its first mutation — the target is an
/// issue (a PR is refused: the ruling grants existing issues only), every
/// label is a `loom:` label, and the body's non-marker text is unchanged —
/// then applying the edit to the served issue exactly as asked and answering
/// with the read-back. A failed check answers the broker's error shape with
/// nothing applied; any other operation is a 404, as the real broker answers
/// an operation it lacks. While `fail_after_body` is set, the body is written
/// and the edit then answers the 502 the real broker answers when a label
/// write fails: `applied` names the steps it confirmed.
fn marker_edit_with(
    state: std::path::PathBuf,
    fail_after_body: Arc<AtomicBool>,
) -> fleet_route::Answer {
    Arc::new(move |path, request| {
        if path != "/v1/apply_marker_edit" {
            return (404, r#"{"error":"unknown_op"}"#.to_owned());
        }
        if state.with_extension("pr").exists() {
            return broker_refusal(
                403,
                "pr_target_rejected",
                "acme/widgets#7 is a pull request; v1 writes to issues only",
            );
        }
        let strings = |key: &str| -> Vec<String> {
            request[key]
                .as_array()
                .expect("the request names its label lists")
                .iter()
                .map(|l| l.as_str().expect("labels are strings").to_owned())
                .collect()
        };
        let (add, remove) = (strings("add_labels"), strings("remove_labels"));
        if let Some(label) = add.iter().chain(&remove).find(|l| !l.starts_with("loom:")) {
            return broker_refusal(
                403,
                "label_refused",
                &format!("{label} is not a loom: label; a marker edit carries loom: labels only"),
            );
        }
        let served: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        let before = served["body"].as_str().unwrap().to_owned();
        let mut body = before.clone();
        if let Some(requested) = request["body"].as_str() {
            if unrelated_text(requested) != unrelated_text(&before) {
                return broker_refusal(
                    403,
                    "body_out_of_scope",
                    "acme/widgets#7: the edit changes text outside park-record and decision \
                     marker blocks (protected line 1)",
                );
            }
            body = requested.to_owned();
        }
        let mut labels: Vec<String> = served["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["name"].as_str().unwrap().to_owned())
            .collect();
        let store = |body: &str, labels: &[String]| {
            std::fs::write(
                &state,
                serde_json::json!({
                    "body": body,
                    "labels": labels.iter().map(|l| serde_json::json!({ "name": l })).collect::<Vec<_>>(),
                    "state": "open",
                })
                .to_string(),
            )
            .unwrap();
        };
        if fail_after_body.load(Ordering::SeqCst) && (!add.is_empty() || !remove.is_empty()) {
            store(&body, &labels);
            return (
                502,
                serde_json::json!({
                    "error": "partially_applied",
                    "status": 502,
                    "request_id": "7d0e9f5a-1446-4000-8000-000000000002",
                    "applied": { "body": body != before, "labels_added": [], "labels_removed": [] },
                })
                .to_string(),
            );
        }
        let mut added = Vec::new();
        for label in add {
            if !labels.contains(&label) {
                labels.push(label.clone());
                added.push(label);
            }
        }
        let mut removed = Vec::new();
        for label in remove {
            if let Some(at) = labels.iter().position(|l| *l == label) {
                labels.remove(at);
                removed.push(label);
            }
        }
        store(&body, &labels);
        (
            200,
            serde_json::json!({
                "number": 7,
                "body_changed": body != before,
                "labels_added": added,
                "labels_removed": removed,
                "replayed": false,
            })
            .to_string(),
        )
    })
}

fn marker_edit(state: std::path::PathBuf) -> fleet_route::Answer {
    marker_edit_with(state, Arc::new(AtomicBool::new(false)))
}

/// A scripted broker that writes the body of every edit and then fails
/// before its first label, until the flag is cleared.
fn marker_edit_failing_after_body(
    state: std::path::PathBuf,
) -> (fleet_route::Answer, Arc<AtomicBool>) {
    let fail = Arc::new(AtomicBool::new(true));
    (marker_edit_with(state, Arc::clone(&fail)), Arc::clone(&fail))
}

const PARK_APPLY: &[&str] = &[
    "park-record",
    "apply",
    "--issue",
    "7",
    "--reason",
    "waiting",
    "--by",
    "builder",
    "--repo",
    "acme/widgets",
    "--remove-label",
    "loom:building",
];
const RETRACT: &[&str] = &[
    "park-record",
    "retract",
    "--issue",
    "7",
    "--blocked-by",
    "5",
    "--reason",
    "landed",
    "--repo",
    "acme/widgets",
];
const DECIDE: &[&str] = &[
    "operator-decision",
    "apply",
    "7",
    "--input",
    "-",
    "--repo",
    "acme/widgets",
    "--remove-label",
    "loom:building",
];

/// Fleet issue reads have a gateway profile. The caller key resolves before
/// any forge read: without it a park or decision edit is refused with the
/// actionable error, the target is not even read, and nothing reaches a
/// writer. Nested filing is not the scoped operation and still stops before
/// the local writer.
#[test]
fn fleet_park_and_decision_writes_stop_before_the_local_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let route = FleetRoute::new(tmp.path(), PARKED_BODY);
    let initial = std::fs::read_to_string(&route.state).unwrap();

    // A preview needs only the reader.
    let preview = route.invoke(
        &[
            "operator-decision",
            "apply",
            "7",
            "--input",
            "-",
            "--dry-run",
            "--repo",
            "acme/widgets",
        ],
        Some(DECISION),
        &[],
    );
    assert!(preview.status.success(), "{}", String::from_utf8_lossy(&preview.stderr));
    assert_eq!(
        std::fs::read_to_string(&route.reader_log).unwrap().trim(),
        "api repos/acme/widgets/issues/7"
    );

    // An edit with no caller key: refused before any forge call, whatever
    // its form — issue or PR, park, retraction or decision.
    let park_pr = [
        "park-record",
        "apply",
        "--pr",
        "7",
        "--reason",
        "waiting",
        "--repo",
        "acme/widgets",
    ];
    let forms: [(&[&str], Option<&str>); 4] = [
        (PARK_APPLY, None),
        (park_pr.as_slice(), None),
        (RETRACT, None),
        (DECIDE, Some(DECISION)),
    ];
    for (args, stdin) in forms {
        let _ = std::fs::remove_file(&route.reader_log);
        let result = route.invoke(args, stdin, &[]);
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success(), "{args:?}: {result:?}");
        assert!(
            err.contains("no fleet-roles caller key")
                && err.contains("FLEET_ROLES_GITHUB_WRITE_KEY"),
            "{args:?}: {err}"
        );
        assert!(
            !route.reader_log.exists(),
            "{args:?}: no forge call may precede the key refusal"
        );
        assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial, "{args:?}");
        assert!(!route.local_log.exists(), "{args:?}: ambient gh received a call");
    }

    // Nested filing is not the scoped operation: no fleet route, and the
    // local writer is never consulted.
    let result = route.invoke(
        &[
            "operator-decision",
            "apply",
            "--new",
            "--title",
            "Question",
            "--input",
            "-",
            "--repo",
            "acme/widgets",
        ],
        Some(DECISION),
        &[],
    );
    let err = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(4), "{err}");
    assert!(err.contains("scoped fleet write broker"), "{err}");
    assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial);
    assert!(!route.local_log.exists());

    // An outage on the configured reader must also stop the workflow.
    std::fs::write(&route.reader_log, "").unwrap();
    std::fs::write(route.reader.join("unavailable"), "").unwrap();
    let result = route.invoke(
        &[
            "park-record",
            "apply",
            "--issue",
            "7",
            "--reason",
            "waiting",
            "--dry-run",
            "--repo",
            "acme/widgets",
        ],
        None,
        &[],
    );
    assert_eq!(result.status.code(), Some(4), "{}", String::from_utf8_lossy(&result.stderr));
    assert!(std::fs::read_to_string(&route.reader_log)
        .unwrap()
        .contains("api repos/acme/widgets/issues/7"));
    assert!(!route.local_log.exists());
    assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial);
}

/// The fleet route of the three existing-issue forms (#14464): each edit is
/// one `apply_marker_edit` to the broker, naming the repository and the
/// issue, with a body that leaves every non-marker line of the original
/// intact and exactly the intended `loom:` labels; the result is read back
/// through the fleet reader, and a repeat that changes nothing sends nothing.
#[test]
fn fleet_park_and_decision_edits_go_through_the_scoped_broker() {
    let tmp = tempfile::tempdir().unwrap();
    let route = FleetRoute::new(tmp.path(), "Some report.");
    let broker = fleet_route::BrokerFake::start(marker_edit(route.state.clone()));
    let env = route.broker_env(&broker);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // A park: the record joins the body, loom:blocked is added and
    // loom:building dropped — one operation, body first.
    route.serve("Some report.", &["loom:building"]);
    let out = route.invoke(PARK_APPLY, None, &env);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("APPLIED=true"), "{stdout}");
    assert!(stdout.contains("BODY_CHANGED=true"), "{stdout}");
    assert!(stdout.contains("LABELS_ADD=loom:blocked\n"), "{stdout}");
    assert!(stdout.contains("LABELS_REMOVE=loom:building\n"), "{stdout}");
    let calls = broker.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].path, "/v1/apply_marker_edit");
    assert_eq!(calls[0].auth, "Bearer test-key-1");
    assert_eq!(calls[0].body["repo"], "acme/widgets");
    assert_eq!(calls[0].body["number"], 7);
    assert_eq!(calls[0].body["add_labels"], serde_json::json!(["loom:blocked"]));
    assert_eq!(calls[0].body["remove_labels"], serde_json::json!(["loom:building"]));
    let park_body = calls[0].body["body"].as_str().unwrap();
    assert!(
        park_body.contains("<!-- loom:park Blocked by: (unstated) by=builder at="),
        "{park_body}"
    );
    assert!(park_body.starts_with("Some report.\n\n"), "{park_body}");
    assert!(calls[0].body["idempotency_key"]
        .as_str()
        .is_some_and(|k| !k.is_empty()));
    assert_eq!(route.served(), (park_body.to_owned(), vec!["loom:blocked".to_owned()]));
    route.assert_no_local_write();

    // Read back through the reader: the same park is now a no-op on the body
    // and has no label left to add, and a repeat sends the broker nothing.
    let dry = route.invoke(
        &[
            "park-record",
            "apply",
            "--issue",
            "7",
            "--reason",
            "waiting",
            "--dry-run",
            "--repo",
            "acme/widgets",
        ],
        None,
        &env,
    );
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert_eq!(dry.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("BODY_CHANGED=false\nLABELS_ADD=\nLABELS_REMOVE=\n"), "{stdout}");
    let again = route.invoke(PARK_APPLY, None, &env);
    let stdout = String::from_utf8_lossy(&again.stdout);
    assert_eq!(again.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("BODY_CHANGED=false\nLABELS_ADD=\nLABELS_REMOVE=\n"), "{stdout}");
    assert_eq!(broker.calls().len(), 1, "a no-op repeat is not a broker call");

    // A retraction: the body only — the marker is demoted and the audit line
    // appended; no label travels.
    route.serve(PARKED_BODY, &["loom:blocked"]);
    let out = route.invoke(RETRACT, None, &env);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("APPLIED=true\nNUMBER=7\nBODY_CHANGED=true\n"), "{stdout}");
    let calls = broker.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let request = &calls[1].body;
    assert_eq!(request["repo"], "acme/widgets");
    assert_eq!(request["number"], 7);
    assert_eq!(request["add_labels"], serde_json::json!([]));
    assert_eq!(request["remove_labels"], serde_json::json!([]));
    let retracted = request["body"].as_str().unwrap();
    assert!(
        retracted
            .contains("`<!-- loom:park Blocked by: #5 by=builder at=2026-11-05T12:00:00Z -->`"),
        "{retracted}"
    );
    assert!(retracted.contains("Park withdrawn: #5"), "{retracted}");
    assert_eq!(route.served().0, retracted);
    route.assert_no_local_write();

    // A decision: the managed section is prepended, an existing park marker
    // survives under the Original report heading, loom:operator is added and
    // loom:building dropped.
    route.serve(PARKED_BODY, &["loom:building"]);
    let out = route.invoke(DECIDE, Some(DECISION), &env);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("LABELS_ADD=loom:operator\n"), "{stdout}");
    assert!(stdout.contains("LABELS_REMOVE=loom:building\n"), "{stdout}");
    let calls = broker.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    let request = &calls[2].body;
    assert_eq!(request["repo"], "acme/widgets");
    assert_eq!(request["number"], 7);
    assert_eq!(request["add_labels"], serde_json::json!(["loom:operator"]));
    assert_eq!(request["remove_labels"], serde_json::json!(["loom:building"]));
    let decided = request["body"].as_str().unwrap();
    assert!(
        decided.starts_with("<!-- loom:operator-decision:start -->\n```decision\n"),
        "{decided}"
    );
    assert!(
        decided.contains(
            "## Original report\n\nSome report.\n\n<!-- loom:park Blocked by: #5 by=builder"
        ),
        "{decided}"
    );
    let (body, labels) = route.served();
    assert_eq!(body, decided);
    assert_eq!(labels, vec!["loom:operator".to_owned()]);
    route.assert_no_local_write();

    // A PR target has no fleet route: the operation is for existing issues
    // (the ruling of 2026-12-06). The broker is the one that knows what the
    // number is, refuses it before any write and says why in its own words,
    // and nothing reaches a local writer.
    route.serve("Some report.", &[]);
    route.serve_pr(true);
    let initial = std::fs::read_to_string(&route.state).unwrap();
    let out = route.invoke(
        &[
            "park-record",
            "apply",
            "--pr",
            "7",
            "--reason",
            "waiting",
            "--repo",
            "acme/widgets",
        ],
        None,
        &env,
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{err}");
    assert!(
        err.contains(
            "park-record apply: the fleet write to #7 failed: fleet broker refused (403 \
             pr_target_rejected): acme/widgets#7 is a pull request; v1 writes to issues only"
        ),
        "{err}"
    );
    let calls = broker.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[3].body["number"], 7);
    assert_eq!(calls[3].body["repo"], "acme/widgets");
    assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial);
    route.assert_no_local_write();
    route.serve_pr(false);

    // Without --repo the edit names the repository its unqualified read
    // lands on: the checkout's origin.
    route.serve("Some report.", &[]);
    let out = route.invoke(
        &[
            "park-record",
            "apply",
            "--issue",
            "7",
            "--reason",
            "waiting",
        ],
        None,
        &env,
    );
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let calls = broker.calls();
    assert_eq!(calls.len(), 5, "{calls:?}");
    assert_eq!(calls[4].body["repo"], "acme/widgets");
    assert_eq!(calls[4].body["number"], 7);
    assert!(
        std::fs::read_to_string(&route.reader_log)
            .unwrap()
            .contains("api repos/{owner}/{repo}/issues/7"),
        "the read was unqualified; the write names what it resolved to"
    );
    route.assert_no_local_write();
}

/// Fail closed, no fallback: a broker refusal, a broker error and an
/// unreachable broker each fail the edit with its forge exit, leave the
/// target exactly as it was, make no second attempt, and never turn to the
/// local credential. The broker's reason reaches stderr as it worded it. A
/// target the reader cannot serve is never sent either.
#[test]
fn fleet_broker_failure_leaves_the_target_untouched_with_no_local_fallback() {
    for (status, answer, expect) in [
        (
            403,
            r#"{"error":"label_not_found","detail":"loom:never-defined is not a label of acme/widgets; sync the repository's labels, then re-apply","status":403,"request_id":"7d0e9f5a-1446-4000-8000-000000000003"}"#,
            "fleet broker refused (403 label_not_found): loom:never-defined is not a label of acme/widgets; sync the repository's labels, then re-apply",
        ),
        (
            409,
            r#"{"error":"marker_edit_conflict","detail":"the issue body changed since this edit; read the current issue and compose a new edit","status":409,"request_id":"7d0e9f5a-1446-4000-8000-000000000004"}"#,
            "fleet broker refused (409 marker_edit_conflict): the issue body changed since this edit; read the current issue and compose a new edit",
        ),
        (
            502,
            r#"{"error":"github_error","status":502,"request_id":"7d0e9f5a-1446-4000-8000-000000000005"}"#,
            "fleet broker refused (502 github_error); the broker kept its reason for its log, under request_id 7d0e9f5a-1446-4000-8000-000000000005",
        ),
        (200, "not json at all", "fleet broker answer unreadable"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let route = FleetRoute::new(tmp.path(), "Some report.");
        route.serve(PARKED_BODY, &["loom:building"]);
        let initial = std::fs::read_to_string(&route.state).unwrap();
        let broker = fleet_route::BrokerFake::start(Arc::new(move |path, request| {
            assert_eq!(path, "/v1/apply_marker_edit");
            assert_eq!(request["repo"], "acme/widgets");
            (status, answer.to_owned())
        }));
        let env = route.broker_env(&broker);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        for (args, stdin, failed) in [
            (PARK_APPLY, None, "park-record apply: the fleet write to #7 failed: "),
            (RETRACT, None, "park-record retract: the fleet write to #7 failed: "),
            (DECIDE, Some(DECISION), "operator-decision: the fleet write to #7 failed: "),
        ] {
            let _ = std::fs::remove_file(&route.reader_log);
            let out = route.invoke(args, stdin, &env);
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(4), "{args:?}: {err}");
            assert!(err.contains(failed) && err.contains(expect), "{args:?}: {err}");
            assert!(
                String::from_utf8_lossy(&out.stdout).is_empty(),
                "{args:?}: stdout on a failed edit"
            );
            assert_eq!(
                std::fs::read_to_string(&route.state).unwrap(),
                initial,
                "{args:?}: the target changed"
            );
            route.assert_no_local_write();
        }
        assert_eq!(broker.calls().len(), 3, "one attempt per edit, no retry");
    }

    // An unreachable broker is the same refusal.
    let tmp = tempfile::tempdir().unwrap();
    let route = FleetRoute::new(tmp.path(), "Some report.");
    route.serve(PARKED_BODY, &["loom:building"]);
    let initial = std::fs::read_to_string(&route.state).unwrap();
    let out = route.invoke(
        PARK_APPLY,
        None,
        &[
            ("GITHUB_WRITE_BROKER_URL", "http://127.0.0.1:1"),
            ("FLEET_ROLES_GITHUB_WRITE_KEY", "test-key-1"),
        ],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{err}");
    assert!(err.contains("fleet broker unreachable"), "{err}");
    assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial);
    route.assert_no_local_write();

    // A target the reader cannot serve — here another repository — is read
    // first, and the failed read is the end of it.
    let tmp = tempfile::tempdir().unwrap();
    let route = FleetRoute::new(tmp.path(), "Some report.");
    let initial = std::fs::read_to_string(&route.state).unwrap();
    let broker = fleet_route::BrokerFake::start(marker_edit(route.state.clone()));
    let env = route.broker_env(&broker);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let elsewhere = [
        "park-record",
        "apply",
        "--issue",
        "7",
        "--reason",
        "waiting",
        "--repo",
        "other/place",
    ];
    let out = route.invoke(&elsewhere, None, &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{err}");
    assert!(err.contains("could not read #7"), "{err}");
    assert!(broker.calls().is_empty(), "an unreadable target is never written");
    assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial);
    route.assert_no_local_write();

    // So is a reader outage on an edit that carries a usable key.
    std::fs::write(route.reader.join("unavailable"), "").unwrap();
    let out = route.invoke(PARK_APPLY, None, &env);
    assert_eq!(out.status.code(), Some(4), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(broker.calls().is_empty());
    assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial);
    route.assert_no_local_write();
}

/// The one broker failure that follows a write (2am#9336): the body landed
/// and a label write did not. The command fails with its forge exit, says
/// exactly what the broker confirmed on the issue and how to finish, writes
/// nothing itself, and a re-run — which composes from a fresh read — sends
/// only what is left of the edit.
#[test]
fn fleet_marker_edit_that_failed_after_the_body_names_what_landed_and_a_rerun_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let route = FleetRoute::new(tmp.path(), "Some report.");
    route.serve("Some report.", &["loom:building"]);
    let (answer, fail) = marker_edit_failing_after_body(route.state.clone());
    let broker = fleet_route::BrokerFake::start(answer);
    let env = route.broker_env(&broker);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // The body is on the issue; no label moved; the command wrote nothing.
    let out = route.invoke(PARK_APPLY, None, &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{err}");
    assert!(
        err.contains(
            "park-record apply: the fleet write to #7 failed: fleet broker refused (502 \
             partially_applied); the broker kept its reason for its log, under request_id \
             7d0e9f5a-1446-4000-8000-000000000002; confirmed on the issue before the failure: \
             body written, labels added [], labels removed []; re-run the command to finish \
             the edit"
        ),
        "{err}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).is_empty(),
        "a failed edit reports nothing as applied: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (landed, labels) = route.served();
    assert!(
        landed.contains("<!-- loom:park Blocked by: (unstated) by=builder at="),
        "the body the broker confirmed is on the issue: {landed}"
    );
    assert_eq!(labels, vec!["loom:building".to_owned()], "no label was written");
    assert_eq!(broker.calls().len(), 1, "no retry from the client");
    route.assert_no_local_write();

    // The broker is whole again: the re-run reads the issue as it is, finds
    // the record already there, and sends only the labels that are left.
    fail.store(false, Ordering::SeqCst);
    let out = route.invoke(PARK_APPLY, None, &env);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        stdout.contains("APPLIED=true\nNUMBER=7\nBODY_CHANGED=false\nLABELS_ADD=loom:blocked\nLABELS_REMOVE=loom:building\n"),
        "{stdout}"
    );
    let calls = broker.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let request = &calls[1].body;
    assert!(request["body"].is_null(), "the body is already in place: {request}");
    assert_eq!(request["add_labels"], serde_json::json!(["loom:blocked"]));
    assert_eq!(request["remove_labels"], serde_json::json!(["loom:building"]));
    let (finished, labels) = route.served();
    assert_eq!(finished, landed, "the re-run left the body alone");
    assert_eq!(labels, vec!["loom:blocked".to_owned()]);
    route.assert_no_local_write();
}

/// The scoped operation carries `loom:` labels only. An edit naming any other
/// label is refused before the broker is contacted — so no body is written
/// ahead of a label the broker would reject — and the target stays as it was.
#[test]
fn fleet_edit_refuses_a_label_outside_loom_before_the_broker() {
    let tmp = tempfile::tempdir().unwrap();
    let route = FleetRoute::new(tmp.path(), "Some report.");
    let broker = fleet_route::BrokerFake::start(marker_edit(route.state.clone()));
    let env = route.broker_env(&broker);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let remove_outside = [
        "park-record",
        "apply",
        "--issue",
        "7",
        "--reason",
        "waiting",
        "--repo",
        "acme/widgets",
        "--remove-label",
        "codex-pilot",
    ];
    let add_outside = [
        "operator-decision",
        "apply",
        "7",
        "--input",
        "-",
        "--repo",
        "acme/widgets",
        "--also-label",
        "codex-pilot",
    ];
    // The removal names a label the issue carries; the addition one it lacks.
    for (args, stdin, labels) in [
        (remove_outside.as_slice(), None, &["loom:building", "codex-pilot"][..]),
        (add_outside.as_slice(), Some(DECISION), &["loom:building"][..]),
    ] {
        route.serve(PARKED_BODY, labels);
        let initial = std::fs::read_to_string(&route.state).unwrap();
        let out = route.invoke(args, stdin, &env);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{args:?}: {err}");
        assert!(
            err.contains("the fleet write to #7 failed")
                && err.contains("loom: labels only, not `codex-pilot`; nothing was sent"),
            "{args:?}: {err}"
        );
        assert_eq!(std::fs::read_to_string(&route.state).unwrap(), initial, "{args:?}");
        route.assert_no_local_write();
    }
    assert!(broker.calls().is_empty(), "nothing was sent");
}

/// `apply --new` files through the real `create-issue.sh`, which calls
/// `$LOOM_DAEMON_BIN forge create-issue`. Both roots reach the same filing
/// handler and return the created URL. The script's duplicate (3) and
/// filing-lock (75) refusals also pass through both roots.
#[test]
fn nested_filing_runs_create_issue_sh_through_both_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = managed_checkout(tmp.path(), "git@github.com:acme/widgets.git");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
    let copy = Command::new("cp")
        .args(["-r"])
        .arg(&src)
        .arg(cwd.join(".loom").join("scripts"))
        .output()
        .unwrap();
    assert!(copy.status.success(), "cp -r defaults/scripts failed");
    let (shim, log) = recording_gh_allowed(tmp.path(), "hello", None);
    let path = format!("{}:/usr/bin:/bin", shim.display());
    let args = [
        "operator-decision",
        "apply",
        "--new",
        "--title",
        "Ship or wait",
        "--input",
        "-",
        "--repo",
        "acme/widgets",
    ];

    for (bin, tag) in [(TOOLS, "nested-tools"), (DAEMON, "nested-daemon")] {
        let _ = std::fs::remove_file(&log);
        let mut c = base(bin, tmp.path(), &cwd);
        c.env("PATH", &path)
            .env("LOOM_LISTING_CACHE_DIR", listing_cache_dir(tmp.path(), tag))
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", listing_cache_dir(tmp.path(), tag))
            .args(args);
        if bin == DAEMON {
            c.env("LOOM_DAEMON_BIN", DAEMON);
        }
        let o = run(c, Some(DECISION));
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "{bin}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(
            out.contains("CREATED=https://github.com/acme/widgets/issues/12"),
            "{bin}: {out}"
        );
        assert!(out.contains("LABELS_ADD=loom:operator"), "{bin}: {out}");
        let calls = std::fs::read_to_string(&log).unwrap();
        let scope_probe = calls
            .find("permissions")
            .unwrap_or_else(|| panic!("{bin}: {calls}"));
        let create = calls
            .find("issue create")
            .unwrap_or_else(|| panic!("{bin}: {calls}"));
        assert!(scope_probe < create, "{bin}: scope must be vetted before filing:\n{calls}");
    }

    // The script's duplicate (3) and filing-lock (75) refusals pass through
    // unchanged on both roots: the handler maps only other failures to 4.
    let script = cwd.join(".loom").join("scripts").join("create-issue.sh");
    for (code, want) in [(3, "duplicate"), (75, "deferred")] {
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho 'create-issue.sh: {want}' >&2\nexit {code}\n"),
        )
        .unwrap();
        for bin in [TOOLS, DAEMON] {
            let mut c = base(bin, tmp.path(), &cwd);
            c.env("PATH", &path)
                .env(
                    "LOOM_LISTING_CACHE_DIR",
                    listing_cache_dir(tmp.path(), &format!("nested-{code}")),
                )
                .env(
                    "LOOM_WRITE_SCOPE_CACHE_DIR",
                    listing_cache_dir(tmp.path(), &format!("nested-{code}")),
                )
                .args(args);
            let o = run(c, Some(DECISION));
            let err = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(code), "{bin}: {err}");
            assert!(err.contains(want), "{bin}: {err}");
        }
    }
}

/// A Gitea checkout is read freely but every write is refused fail-closed:
/// with no resolvable Gitea connection the probe answers Unknown and #9548
/// turns that into a refusal — the existing adapter/decline contract, served
/// identically from both binaries.
#[test]
fn a_gitea_origin_is_read_but_never_written_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = managed_checkout(tmp.path(), "git@gitea.example.com:acme/widgets.git");
    std::fs::write(cwd.join(".loom").join("config.json"), "{\"forge\":{\"type\":\"gitea\"}}")
        .unwrap();
    let (shim, log) = recording_gh_allowed(tmp.path(), PARKED_BODY, None);
    for (args, stdin) in [
        (
            vec![
                "park-record",
                "apply",
                "--issue",
                "7",
                "--reason",
                "operator",
                "--repo",
                "acme/widgets",
            ],
            None,
        ),
        (
            vec![
                "operator-decision",
                "apply",
                "7",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
            ],
            Some(DECISION),
        ),
        (
            vec![
                "park-record",
                "retract",
                "--issue",
                "7",
                "--blocked-by",
                "5",
                "--reason",
                "r",
                "--repo",
                "acme/widgets",
            ],
            None,
        ),
    ] {
        for bin in [TOOLS, DAEMON] {
            let _ = std::fs::remove_file(&log);
            let o = shim_run(bin, tmp.path(), &cwd, &shim, &args, stdin);
            let err = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(4), "{bin} {args:?}: {err}");
            assert!(err.contains("#9548"), "{bin} {args:?} must name the refusal: {err}");
            assert!(err.contains("Gitea"), "{bin} {args:?}: {err}");
            assert!(
                !String::from_utf8_lossy(&o.stdout).contains("APPLIED=true"),
                "{bin} {args:?} must not report a write"
            );
            let calls = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(
                calls.contains("api repos/acme/widgets/issues/7"),
                "{bin} {args:?} did not read the issue before the write was refused:\n{calls}"
            );
            assert!(!calls.contains("-X"), "{bin} {args:?} issued a forge mutation:\n{calls}");
        }
    }
}

/// The contract ordering under failure: a body write that fails leaves no
/// label behind — no `loom:blocked` POST, no `loom:operator` POST, no
/// retract to report — on both binaries (`park-record apply` and
/// `operator-decision apply` exit 4; stdout reports no write).
#[test]
fn a_failed_body_write_adds_no_label() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = managed_checkout(tmp.path(), "git@github.com:acme/widgets.git");
    let fail_flag = tmp.path().join("fail-patch");
    std::fs::write(&fail_flag, "").unwrap();
    let (shim, log) = recording_gh_allowed(tmp.path(), "hello world", Some(&fail_flag));
    for (args, stdin, want_msg) in [
        (
            vec![
                "park-record",
                "apply",
                "--issue",
                "7",
                "--reason",
                "operator",
                "--repo",
                "acme/widgets",
            ],
            None,
            "no label applied",
        ),
        (
            vec![
                "operator-decision",
                "apply",
                "7",
                "--input",
                "-",
                "--repo",
                "acme/widgets",
            ],
            Some(DECISION),
            "body write to #7 failed, no label applied",
        ),
    ] {
        for bin in [TOOLS, DAEMON] {
            let _ = std::fs::remove_file(&log);
            let o = shim_run(bin, tmp.path(), &cwd, &shim, &args, stdin);
            let err = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(4), "{bin} {args:?}: {err}");
            assert!(err.contains(want_msg), "{bin} {args:?}: {err}");
            assert!(
                !String::from_utf8_lossy(&o.stdout).contains("APPLIED=true"),
                "{bin} {args:?} must not report a write"
            );
            let calls = std::fs::read_to_string(&log).unwrap();
            assert!(
                calls.contains("-X PATCH"),
                "{bin} {args:?} never attempted the body write:\n{calls}"
            );
            assert!(
                !calls.contains("-X POST") && !calls.contains("-X DELETE"),
                "{bin} {args:?} labeled a failed body write:\n{calls}"
            );
        }
    }
}

/// `capabilities --json` lists exactly the nine served subcommands.
#[test]
fn capabilities_list_park_record_and_operator_decision() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = base(TOOLS, tmp.path(), tmp.path());
    c.args(["capabilities", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&run(c, None).stdout).unwrap();
    let cmds: Vec<&str> = v["tools_commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    for want in [
        "park-record render",
        "park-record parse",
        "park-record apply",
        "park-record released",
        "park-record decision",
        "park-record retract",
        "operator-decision validate",
        "operator-decision apply",
        "operator-decision resolve",
    ] {
        assert!(cmds.contains(&want), "{want} missing from {cmds:?}");
    }
}

/// #14488: `capabilities --json` lists all served issue-lease verbs.
#[test]
fn capabilities_list_the_issue_lease_verbs() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = base(TOOLS, tmp.path(), tmp.path());
    c.args(["capabilities", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&run(c, None).stdout).unwrap();
    let cmds: Vec<&str> = v["tools_commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    for want in [
        "lease ensure",
        "lease publish",
        "lease fence",
        "lease co-occupancy",
        "lease release",
        "lease renewer",
    ] {
        assert!(cmds.contains(&want), "{want} missing from {cmds:?}");
    }
}

/// #17630: the `lease fence --help` probe `sweep-lease-fence.sh` uses to
/// select the native fence answers identically from both binaries, with
/// `mode` unset.
#[test]
fn lease_fence_probe_matches_loom_daemon_with_mode_unset() {
    let tmp = tempfile::tempdir().unwrap();
    let run_one = |bin: &str| {
        let mut c = base(bin, tmp.path(), tmp.path());
        c.env_remove("LOOM_MODE").args(["lease", "fence", "--help"]);
        run(c, None)
    };
    let (t, d) = (run_one(TOOLS), run_one(DAEMON));
    assert_eq!(t.status.code(), d.status.code());
    assert_eq!(t.status.code(), Some(0));
}

/// #14488: the offline `lease renewer` probe the scripts use to select a binary
/// answers identically from both binaries, with `mode` unset.
#[test]
fn lease_renewer_probe_matches_loom_daemon_with_mode_unset() {
    let tmp = tempfile::tempdir().unwrap();
    for argv in [
        &["lease", "renewer", "--help"][..],
        &["lease", "renewer", "sanitize-exec", "--check"],
    ] {
        let run_one = |bin: &str| {
            let mut c = base(bin, tmp.path(), tmp.path());
            c.env_remove("LOOM_MODE").args(argv);
            run(c, None)
        };
        let (t, d) = (run_one(TOOLS), run_one(DAEMON));
        assert_eq!(t.status.code(), d.status.code(), "{argv:?}");
        assert_eq!(t.status.code(), Some(0), "{argv:?}");
    }
}

#[path = "loom_tools_slice/pr_lease.rs"]
mod pr_lease;

// ---- #14429: top-level reads and config inspection -------------------------
//
// `base()` gives a clean install: no `loom-daemon` on PATH, no fleet routing,
// no forge credential. Every command runs through the same handler
// `loom-daemon` runs, so `parity` (identical stdout and exit code) is the
// contract; the handlers were read before migrating and none of the served
// forms writes (#14396 holds the writes).

#[test]
fn top_level_reads_match_loom_daemon_with_no_daemon_or_forge() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();

    // `labels`: the registry is embedded, so every read form is deterministic
    // and offline; `check` in a dir with no labels.yml exits 2 on both sides.
    parity(&["labels", "list"], None, cwd, cwd);
    parity(&["labels", "list", "--property", "skip"], None, cwd, cwd);
    let unknown = parity(&["labels", "list", "--property", "bogus"], None, cwd, cwd);
    assert_eq!(unknown.status.code(), Some(2));
    let got = parity(&["labels", "get", "loom:issue"], None, cwd, cwd);
    assert_eq!(got.status.code(), Some(0));
    let missed = parity(&["labels", "get", "no-such-label"], None, cwd, cwd);
    assert_eq!(missed.status.code(), Some(1));
    parity(&["labels", "aliases", "loom:issue"], None, cwd, cwd);
    parity(&["labels", "generate"], None, cwd, cwd);
    let unchecked = parity(&["labels", "check"], None, cwd, cwd);
    assert_eq!(unchecked.status.code(), Some(2));

    // `check-points-marker`: stdin in, exit code is the verdict.
    let ok = parity(
        &["check-points-marker", "--issue", "42"],
        Some("x\n<!-- loom:points=3 -->\n"),
        cwd,
        cwd,
    );
    assert_eq!(ok.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ok.stdout).contains("is pointed 3"));
    let blocked =
        parity(&["check-points-marker", "--issue", "42"], Some("no marker here\n"), cwd, cwd);
    assert_eq!(blocked.status.code(), Some(1));

    // `label-duplicates`: one file in, the count on stdout.
    let labels = cwd.join("labels.yml");
    std::fs::write(&labels, "- name: a\n- name: b\n- name: a\n").unwrap();
    let dup = parity(&["label-duplicates", labels.to_str().unwrap()], None, cwd, cwd);
    assert_eq!(dup.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&dup.stdout).trim(), "1");

    // `duplicate-scan`: the pool is stdin; no forge call.
    parity(
        &[
            "duplicate-scan",
            "--pool",
            "open-issues",
            "--title",
            "Fix the widget",
        ],
        Some("[]"),
        cwd,
        cwd,
    );

    // `affected-files`: not a git checkout -> "could not run" (3), not a verdict.
    let body = cwd.join("body.md");
    std::fs::write(&body, "A report.\n").unwrap();
    let could_not = parity(
        &[
            "affected-files",
            "check",
            "--body-file",
            body.to_str().unwrap(),
        ],
        None,
        cwd,
        cwd,
    );
    assert_eq!(could_not.status.code(), Some(3));

    // `pr-queue`: the offline REST pull array needs no forge.
    let prs = cwd.join("prs.json");
    std::fs::write(&prs, "[]").unwrap();
    parity(
        &[
            "pr-queue",
            "--role",
            "judge",
            "--input",
            prs.to_str().unwrap(),
        ],
        None,
        cwd,
        cwd,
    );

    // `premise-check`: hermetic mode is forge-free; out of scope is exit 0.
    let out = parity(
        &[
            "premise-check",
            "--body-file",
            body.to_str().unwrap(),
            "--title",
            "T",
        ],
        None,
        cwd,
        cwd,
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("SCOPE=out"));
}

/// Commands whose read path reaches the forge fail identically with no
/// credential (the daemon's route is shed by the clean env, so both roots
/// speak to the same absent `gh`), and `check-stale-blocked` keeps its
/// always-exit-0 advisory contract.
#[test]
fn forge_reaching_reads_fail_identically_without_a_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();

    // `check-stale-blocked` reports unevaluated and exits 0 — it never
    // guesses, and never relabels.
    let stale = parity(&["check-stale-blocked", "--json"], None, cwd, cwd);
    assert_eq!(stale.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&stale.stdout).contains("unevaluated"));

    // `pr-queue` without `--input` fetches with the person's own `gh`.
    parity(&["pr-queue", "--role", "judge"], None, cwd, cwd);
    // `premise-check --issue` is forge mode.
    parity(&["premise-check", "--issue", "7"], None, cwd, cwd);
    // `labels undeclared` / `migrate`'s dry runs read the repo's labels.
    parity(
        &[
            "labels",
            "undeclared",
            "--repo",
            "acme/widgets",
            "--labels-file",
            "missing.yml",
        ],
        None,
        cwd,
        cwd,
    );
    parity(&["labels", "migrate", "--repo", "acme/widgets", "--json"], None, cwd, cwd);
    // `forge-probe` without config or credential is "could not run" (2).
    let probe = parity(&["forge-probe"], None, cwd, cwd);
    assert_eq!(probe.status.code(), Some(2));
}

#[test]
fn config_inspection_matches_loom_daemon() {
    use loom_daemon::session_scratch::ROOT_ENV;
    use loom_daemon::worktree_reaper::WORKTREE_REAPER_DISK_WARN_ENV;

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();

    // `skip-labels`: the four renderings, offline.
    parity(&["skip-labels"], None, cwd, cwd);
    parity(&["skip-labels", "--json"], None, cwd, cwd);
    parity(&["skip-labels", "--jq-not"], None, cwd, cwd);
    parity(&["skip-labels", "--search"], None, cwd, cwd);

    // `hooks-home`: same HOME, so both roots unpack the same payload and
    // print the same directory.
    let home = parity(&["hooks-home"], None, cwd, cwd);
    assert_eq!(home.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&home.stdout).contains("hooks-home"));

    // `guards`: the status report (a diagnostic, always exit 0) and the
    // remote-exec classifier agree byte for byte.
    //
    // The report quotes the scratch volume's free GB, which each process
    // probes live, and that reading decides the `SCRATCH-ROOT-LOW-DISK`
    // warning (#17911): two processes a moment apart read different numbers.
    // The scratch root is pinned for both binaries instead, so nothing live
    // reaches the compared bytes.
    let status = |env: &[(&str, &str)]| {
        let out = parity_env(&["guards", "status", "--json"], env, None, cwd, cwd);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let warns = |report: &serde_json::Value, headline: &str| {
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["headline"] == headline)
    };

    // A refused root is never probed: the reading is unknown and the warning
    // is `SCRATCH-ROOT-REJECTED`, never the low-disk one.
    let report = status(&[(ROOT_ENV, "relative/scratch")]);
    assert_eq!(
        (&report["scratch"]["root"], &report["scratch"]["free_gb"]),
        (&serde_json::Value::Null, &serde_json::Value::Null)
    );
    assert!(warns(&report, "SCRATCH-ROOT-REJECTED"));
    assert!(!warns(&report, "SCRATCH-ROOT-LOW-DISK"));

    // On Linux procfs reports zero space free without allocating any, so the
    // reading is a fixed `0` below the pinned floor: the low-disk warning and
    // its figure are compared byte for byte.
    if cfg!(target_os = "linux") {
        let volume = tempfile::tempdir().unwrap();
        let root = volume.path().join("proc");
        std::os::unix::fs::symlink("/proc", &root).unwrap();
        assert_eq!(loom_daemon::disk_headroom::path_free_gb(&root), Some(0));
        let report = status(&[
            (ROOT_ENV, root.to_str().unwrap()),
            (WORKTREE_REAPER_DISK_WARN_ENV, "1"),
        ]);
        assert_eq!(report["scratch"]["root"], serde_json::json!(root));
        assert_eq!(report["scratch"]["free_gb"], 0);
        assert_eq!(report["scratch"]["warn_free_gb"], 1);
        assert!(warns(&report, "SCRATCH-ROOT-LOW-DISK"));
        assert!(!warns(&report, "SCRATCH-ROOT-REJECTED"));
    }
    parity(
        &[
            "guards",
            "remote-exec",
            "--for-command",
            "ssh deploy-host rm -rf /srv/app",
        ],
        None,
        cwd,
        cwd,
    );

    // `roles draw`: config resolution over the same workspace root.
    parity(&["roles", "draw", "--json"], None, cwd, cwd);

    // `install-compat show`: the same contract object from both binaries.
    parity(&["install-compat", "show", "--json"], None, cwd, cwd);

    // `forge-inventory`: the embedded manifest, no forge call.
    parity(&["forge-inventory", "validate"], None, cwd, cwd);
    parity(&["forge-inventory", "report"], None, cwd, cwd);
    parity(&["forge-inventory", "probe-manifest", "--profile", "delivery"], None, cwd, cwd);
}

/// A write form is refused before any handler runs, with a status no read
/// form uses as data (the writes are #14396). `loom-daemon` still serves
/// them, so this runs the tools binary only.
#[test]
fn write_forms_of_the_new_commands_are_refused_with_exit_64() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["labels", "generate", "--write"][..],
        &[
            "labels",
            "undeclared",
            "--repo",
            "acme/widgets",
            "--labels-file",
            "labels.yml",
            "--prune",
        ],
        &["labels", "migrate", "--apply"],
        &[
            "forge-probe",
            "--live-write",
            "--origin",
            "https://gitea.example.com",
        ],
        &["forge-inventory", "gate", "--update"],
    ] {
        let mut c = base(TOOLS, tmp.path(), tmp.path());
        c.args(args);
        let o = run(c, None);
        assert_eq!(o.status.code(), Some(64), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(o.stdout.is_empty(), "{args:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("#14396"), "{args:?}: {err}");
    }
}

#[test]
fn label_writes_are_refused_before_mode_resolution() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let gh = tmp.path().join("gh");
    let marker = tmp.path().join("gh-called");
    std::fs::write(&gh, "#!/bin/sh\n: > gh-called\nexit 97\n").unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();

    for (mode, read_error) in [
        (None, "LOOM_GH_GATEWAY_DIR"),
        (Some("invalid-test-mode"), "invalid mode"),
    ] {
        for (args, write_flag) in [
            (
                &[
                    "labels",
                    "undeclared",
                    "--repo",
                    "acme/widgets",
                    "--labels-file",
                    "f",
                ][..],
                "--prune",
            ),
            (&["labels", "migrate"][..], "--apply"),
        ] {
            let command = || {
                let mut c = base(TOOLS, tmp.path(), tmp.path());
                c.env_remove("LOOM_MODE")
                    .env("LOOM_GH_GATEWAY_DIR", tmp.path())
                    .env("LOOM_GH_BIN", &gh)
                    .args(args);
                if let Some(mode) = mode {
                    c.env("LOOM_MODE", mode);
                }
                c
            };
            let mut write = command();
            write.arg(write_flag);
            let refused = run(write, None);
            let err = String::from_utf8_lossy(&refused.stderr);
            assert_eq!(refused.status.code(), Some(64), "{mode:?} {args:?} {write_flag}: {err}");
            assert!(refused.stdout.is_empty() && err.contains("#14396"), "{err}");

            let read = run(command(), None);
            let err = String::from_utf8_lossy(&read.stderr);
            assert_eq!(read.status.code(), Some(1), "{mode:?} {args:?}: {err}");
            assert!(read.stdout.is_empty() && err.contains(read_error), "{err}");
        }
    }
    assert!(!marker.exists(), "mode validation or refusal reached the fake forge");
}

/// Design §7.3 / §10.3: a forge-reaching form resolves `mode` first; an
/// inherited gateway variable with `mode` unset is the actionable error, and
/// an offline form with the same environment is not gated at all.
#[test]
fn forge_reaching_new_commands_resolve_mode_first() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    let gated = |args: &[&str], stdin: Option<&str>| {
        let mut c = base(TOOLS, home.path(), wt.path());
        c.env_remove("LOOM_MODE")
            .env("LOOM_GH_GATEWAY_DIR", gw.path())
            .args(args);
        run(c, stdin)
    };
    for args in [
        &["check-stale-blocked", "--json"][..],
        &["pr-queue", "--role", "judge"],
        &["premise-check", "--issue", "7"],
        &[
            "labels",
            "undeclared",
            "--repo",
            "acme/widgets",
            "--labels-file",
            "f",
        ],
        &["labels", "migrate"],
        &["forge-probe", "--origin", "https://gitea.example.com"],
    ] {
        let o = gated(args, None);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("LOOM_GH_GATEWAY_DIR") && err.contains("LOOM_MODE=session"),
            "{args:?}: {err}"
        );
        assert!(o.stdout.is_empty(), "{args:?}");
    }
    // Offline forms with the same environment just run.
    std::fs::write(wt.path().join("body.md"), "A report.\n").unwrap();
    std::fs::write(wt.path().join("prs.json"), "[]").unwrap();
    for (args, stdin, want) in [
        (&["labels", "list"][..], None, 0),
        (&["skip-labels", "--json"], None, 0),
        (&["duplicate-scan", "--pool", "open-issues", "--title", "t"], Some("[]"), 0),
        (&["premise-check", "--body-file", "body.md", "--title", "T"], None, 0),
        (&["pr-queue", "--role", "judge", "--input", "prs.json"], None, 0),
    ] {
        let o = gated(args, stdin);
        assert_eq!(o.status.code(), Some(want), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }
}

/// `capabilities --json` lists the new families, and `loom-daemon
/// install-compat show --json` prints the same list.
#[test]
fn capabilities_list_the_new_reads_and_config_inspection() {
    let tmp = tempfile::tempdir().unwrap();
    let t = run(
        {
            let mut c = base(TOOLS, tmp.path(), tmp.path());
            c.args(["capabilities", "--json"]);
            c
        },
        None,
    );
    assert_eq!(t.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&t.stdout).unwrap();
    let cmds: Vec<&str> = v["tools_commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    for want in [
        "labels",
        "pr-queue",
        "premise-check",
        "duplicate-scan",
        "check-points-marker",
        "label-duplicates",
        "forge-probe",
        "forge-inventory",
        "affected-files",
        "check-stale-blocked",
        "skip-labels",
        "roles",
        "guards",
        "install-compat",
        "hooks-home",
    ] {
        assert!(cmds.contains(&want), "{want} missing from {cmds:?}");
    }
    let d = run(
        {
            let mut c = base(DAEMON, tmp.path(), tmp.path());
            c.args(["install-compat", "show", "--json"]);
            c
        },
        None,
    );
    let dv: serde_json::Value = serde_json::from_slice(&d.stdout).unwrap();
    assert_eq!(dv["tools_commands"], v["tools_commands"]);
}

// ---------------------------------------------------------------------------
// `claim` family (#14487): the checkout-local claim commands, served by the
// same `script_helpers::claim::run` handler from both binaries.
// ---------------------------------------------------------------------------

/// A checkout root (`.git` + `.loom`) with a nested directory to run from, so
/// every test also proves root discovery from a subdirectory.
struct Checkout {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    sub: std::path::PathBuf,
}

impl Checkout {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir(root.join(".loom")).unwrap();
        let sub = root.join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();
        Self {
            _tmp: tmp,
            root,
            sub,
        }
    }

    fn lock(&self, issue: u32) -> std::path::PathBuf {
        self.root
            .join(".loom/claims")
            .join(format!("issue-{issue}.lock"))
    }

    fn claim_json(&self, issue: u32) -> String {
        std::fs::read_to_string(self.lock(issue).join("claim.json")).unwrap()
    }

    /// Run `claim <args>` with `bin` from the checkout's subdirectory, in a
    /// clean environment with `mode` (when given) and no daemon anywhere.
    fn claim(&self, bin: &str, mode: Option<&str>, args: &[&str]) -> Output {
        let mut c = Command::new(bin);
        c.current_dir(&self.sub)
            .env_clear()
            .env("HOME", &self.root)
            .env("PATH", "/usr/bin:/bin")
            .arg("claim")
            .args(args);
        if let Some(m) = mode {
            c.env("LOOM_MODE", m);
        }
        run(c, None)
    }
}

/// `mode` values the family must behave identically under, `None` being unset.
const CLAIM_MODES: [Option<&str>; 4] = [None, Some("session"), Some("local-daemon"), Some("fleet")];

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Replace every `YYYY-MM-DDTHH:MM:SSZ` timestamp so output from two
/// checkouts compares equal.
fn mask_timestamps(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let is_ts = i + 20 <= b.len()
            && b[i..i + 20].iter().enumerate().all(|(k, c)| match k {
                4 | 7 => *c == b'-',
                10 => *c == b'T',
                13 | 16 => *c == b':',
                19 => *c == b'Z',
                _ => c.is_ascii_digit(),
            });
        if is_ts {
            out.push_str("<ts>");
            i += 20;
        } else {
            out.push(b[i] as char);
            i += 1;
        }
    }
    out
}

/// All six verbs, the competing owner and every exit code, from a
/// subdirectory, with no daemon, under each `mode` (including unset).
#[test]
fn claim_family_works_offline_in_every_mode_with_the_winner_intact() {
    for mode in CLAIM_MODES {
        let co = Checkout::new();
        let t = |args: &[&str]| co.claim(TOOLS, mode, args);

        // Acquire as A (0): the lock lands under the checkout root.
        assert_eq!(code(&t(&["claim", "42", "agent-a", "3600"])), 0, "{mode:?}");
        assert!(co.lock(42).is_dir(), "{mode:?}: lock under the checkout root");
        assert!(!co.sub.join(".loom").exists(), "{mode:?}: nothing under the cwd");
        let saved = co.claim_json(42);
        let v: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(v["agent_id"], "agent-a");
        assert_eq!(v["ttl_seconds"], 3600);

        // check (0) and list show the claim.
        let check = t(&["check", "42"]);
        assert_eq!(code(&check), 0, "{mode:?}");
        assert!(stdout(&check).contains("agent-a"), "{mode:?}");
        let list = t(&["list"]);
        assert_eq!(code(&list), 0, "{mode:?}");
        assert!(
            stdout(&list).contains("Issue #42 - Agent: agent-a"),
            "{mode:?}: {}",
            stdout(&list)
        );

        // A competing owner B: existing claim (1), mismatch (4) on extend and
        // release. Each refusal leaves the winner's record byte-identical.
        assert_eq!(code(&t(&["claim", "42", "agent-b", "60"])), 1, "{mode:?}");
        assert_eq!(co.claim_json(42), saved, "{mode:?}: after competing claim");
        assert_eq!(code(&t(&["extend", "42", "agent-b", "9999"])), 4, "{mode:?}");
        assert_eq!(co.claim_json(42), saved, "{mode:?}: after foreign extend");
        assert_eq!(code(&t(&["release", "42", "agent-b"])), 4, "{mode:?}");
        assert!(co.lock(42).is_dir(), "{mode:?}: foreign release kept the lock");
        assert_eq!(co.claim_json(42), saved, "{mode:?}: after foreign release");

        // Extend as A with a distinct TTL: owner kept, TTL and expiry updated.
        assert_eq!(code(&t(&["extend", "42", "agent-a", "7200"])), 0, "{mode:?}");
        let v2: serde_json::Value = serde_json::from_str(&co.claim_json(42)).unwrap();
        assert_eq!(v2["agent_id"], "agent-a", "{mode:?}");
        assert_eq!(v2["ttl_seconds"], 7200, "{mode:?}");
        assert_eq!(v2["claimed_at"], v["claimed_at"], "{mode:?}");
        assert!(v2["expires_at"].as_str() > v["expires_at"].as_str(), "{mode:?}");

        // Release as A (0): the lock directory is gone; check then reports 3.
        assert_eq!(code(&t(&["release", "42", "agent-a"])), 0, "{mode:?}");
        assert!(!co.lock(42).exists(), "{mode:?}: released");
        assert_eq!(code(&t(&["check", "42"])), 3, "{mode:?}");
        assert_eq!(code(&t(&["release", "42", "agent-a"])), 3, "{mode:?}");
        assert_eq!(code(&t(&["extend", "42", "agent-a"])), 3, "{mode:?}");

        // Bad input (2).
        assert_eq!(code(&t(&["claim", "not-a-number"])), 2, "{mode:?}");
        assert_eq!(code(&t(&["check"])), 2, "{mode:?}");
        assert_eq!(code(&t(&["extend", "42"])), 2, "{mode:?}");
        assert_eq!(code(&t(&["bogus"])), 2, "{mode:?}");
    }
}

/// Cleanup removes only the expired claim and leaves the live one untouched.
#[test]
fn claim_cleanup_removes_only_the_expired_claim() {
    for mode in CLAIM_MODES {
        let co = Checkout::new();
        assert_eq!(code(&co.claim(TOOLS, mode, &["claim", "7", "live-agent", "3600"])), 0);
        let live = co.claim_json(7);
        // An expired claim, seeded directly in the on-disk format.
        std::fs::create_dir_all(co.lock(8)).unwrap();
        std::fs::write(
            co.lock(8).join("claim.json"),
            r#"{"issue":8,"agent_id":"ghost","claimed_at":"2020-01-01T00:00:00Z","expires_at":"2020-01-01T00:30:00Z","ttl_seconds":1800}"#,
        )
        .unwrap();

        assert_eq!(code(&co.claim(TOOLS, mode, &["cleanup"])), 0, "{mode:?}");
        assert!(!co.lock(8).exists(), "{mode:?}: expired claim removed");
        assert!(co.lock(7).is_dir(), "{mode:?}: live claim kept");
        assert_eq!(co.claim_json(7), live, "{mode:?}: live record untouched");
    }
}

/// `loom-tools claim` and `loom-daemon claim` agree on exit code and stdout
/// for the same sequence, each run in its own equivalent checkout so one
/// binary's mutations cannot affect the other's result.
#[test]
fn claim_family_matches_loom_daemon_on_separate_checkouts() {
    for mode in CLAIM_MODES {
        let (ct, cd) = (Checkout::new(), Checkout::new());
        for args in [
            vec!["claim", "5", "agent-a", "3600"],
            vec!["claim", "5", "agent-b"],
            vec!["check", "5"],
            vec!["list"],
            vec!["extend", "5", "agent-b"],
            vec!["extend", "5", "agent-a", "100"],
            vec!["release", "5", "agent-b"],
            vec!["release", "5", "agent-a"],
            vec!["check", "5"],
            vec!["release", "5"],
            vec!["claim", "x"],
            vec!["cleanup"],
            vec!["list"],
            vec!["help"],
            vec![],
        ] {
            let (t, d) = (ct.claim(TOOLS, mode, &args), cd.claim(DAEMON, mode, &args));
            assert_eq!(code(&t), code(&d), "{mode:?} {args:?}: exit code differs");
            assert_eq!(
                mask_timestamps(&stdout(&t)),
                mask_timestamps(&stdout(&d)),
                "{mode:?} {args:?}: stdout differs"
            );
        }
    }
}

/// Outside a Loom checkout the family exits 2, as the daemon does.
#[test]
fn claim_outside_a_checkout_exits_2() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = base(TOOLS, tmp.path(), tmp.path());
    c.args(["claim", "check", "1"]);
    assert_eq!(code(&run(c, None)), 2);
}

/// `capabilities --json` lists the claim family.
#[test]
fn capabilities_list_the_claim_family() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = base(TOOLS, tmp.path(), tmp.path());
    c.args(["capabilities", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&run(c, None).stdout).unwrap();
    assert!(
        v["tools_commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "claim"),
        "claim missing from {v}"
    );
}

// ---- #14520: the merge-queue actions --------------------------------------
//
// Both roots parse the one `ForgeAction` tree and run the one
// `forge_merge_queue::handle`, so the real binaries must agree on stdout and
// exit code. `base()` has no `champion.mergeMode`, so the default (`direct`)
// applies unless a test sets `LOOM_MERGE_MODE`.

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn queue_verbs() -> Vec<Vec<&'static str>> {
    vec![
        vec!["forge", "merge-queue", "reconcile", "--mode-only"],
        vec!["forge", "merge-queue", "reconcile", "--pr", "7"],
        vec!["forge", "merge-queue", "step", "7", "--approved-sha", SHA],
        vec![
            "forge",
            "merge-queue",
            "revoke",
            "7",
            "--reason",
            "stale-verdict",
        ],
        vec![
            "forge",
            "merge-queue",
            "enqueue",
            "7",
            "--approved-sha",
            SHA,
        ],
        vec!["forge", "merge-queue", "dequeue", "7"],
        vec![
            "forge",
            "merge-queue",
            "handoff",
            "7",
            "--approved-sha",
            SHA,
        ],
    ]
}

/// Direct mode (the default): `reconcile` (with or without `--mode-only`) and
/// `step` answer `DIRECT` before any forge call, identically from both
/// binaries, with no credential, no `gh`, and `LOOM_MODE` unset behind a leaked
/// gateway variable, which would be an error for a gated verb.
#[test]
fn merge_queue_direct_mode_short_circuits_match_loom_daemon_without_a_forge() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    for args in queue_verbs()
        .into_iter()
        .filter(|a| matches!(a[2], "reconcile" | "step"))
    {
        let run_one = |bin: &str| {
            let mut c = base(bin, home.path(), wt.path());
            c.env_remove("LOOM_MODE")
                .env("LOOM_GH_GATEWAY_DIR", gw.path())
                .args(&args);
            run(c, None)
        };
        let t = run_one(TOOLS);
        let d = run_one(DAEMON);
        let err = String::from_utf8_lossy(&t.stderr);
        assert!(
            !err.contains("LOOM_GH_GATEWAY_DIR"),
            "{args:?} must not be mode-gated in direct mode: {err}"
        );
        assert_eq!(t.status.code(), Some(0), "{args:?}: {err}");
        assert_eq!(t.status.code(), d.status.code(), "{args:?}: {err}");
        assert_eq!(t.stdout, d.stdout, "{args:?}");
        let out = String::from_utf8_lossy(&t.stdout);
        assert!(out.starts_with("LOOM-MERGE-QUEUE-DIRECT"), "{args:?}: {out}");
    }
}

/// The verbs `write_target` vets, and the queue-mode paths, may reach the
/// forge, so the mode gate runs first; `reconcile --mode-only` reads and
/// writes nothing and is not gated; the two checks are gated in every mode.
#[test]
fn merge_queue_mode_gate_follows_the_resolved_merge_mode() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let gw = tempfile::tempdir().unwrap();
    let gated = |args: &[&str], merge_mode: Option<&str>| {
        let mut c = base(TOOLS, home.path(), wt.path());
        c.env_remove("LOOM_MODE")
            .env("LOOM_GH_GATEWAY_DIR", gw.path())
            .args(args);
        if let Some(m) = merge_mode {
            c.env("LOOM_MERGE_MODE", m);
        }
        run(c, None)
    };
    let assert_gated = |args: &[&str], merge_mode: Option<&str>| {
        let o = gated(args, merge_mode);
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{args:?} {merge_mode:?}: {err}");
        assert!(
            err.contains("LOOM_GH_GATEWAY_DIR") && err.contains("LOOM_MODE=session"),
            "{args:?} {merge_mode:?}: {err}"
        );
        assert!(o.stdout.is_empty(), "{args:?} {merge_mode:?}");
    };
    for args in queue_verbs()
        .into_iter()
        .filter(|a| !a.contains(&"--mode-only"))
    {
        assert_gated(&args, Some("queue"));
        // Vetted before the handler's direct-mode refusal: gated in every mode.
        if matches!(args[2], "enqueue" | "dequeue" | "handoff" | "revoke") {
            assert_gated(&args, None);
        }
    }
    assert_gated(&["forge", "merge-queue", "group-check", "--commit", SHA], None);
    assert_gated(
        &[
            "forge",
            "merge-queue",
            "authorize-check",
            "7",
            "--pr-head",
            SHA,
        ],
        None,
    );
    // `reconcile --mode-only` is observable with no forge effect and no mode.
    let o = gated(&["forge", "merge-queue", "reconcile", "--mode-only"], Some("queue"));
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        "LOOM-MERGE-QUEUE-MODE queue execution=enabled"
    );
}

/// A `gh` that records every argv and fails every call: any write it were
/// asked to make would show up in the log.
fn failing_gh(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("gh-calls.log");
    let path = dir.join("gh");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho 'gh: not authorized' >&2\nexit 1\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Queue mode with a target the writer cannot vet (an unreadable scope): the
/// writing verbs refuse or report "nothing confirmed" and make no remote
/// mutation, and `loom-tools` and `loom-daemon` agree on every answer.
#[test]
fn merge_queue_unreadable_scope_makes_no_remote_mutation() {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    failing_gh(bin.path());
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let args_list: Vec<Vec<&str>> = vec![
        vec![
            "forge",
            "merge-queue",
            "reconcile",
            "--pr",
            "7",
            "--repo",
            "acme/widgets",
        ],
        vec![
            "forge",
            "merge-queue",
            "step",
            "7",
            "--approved-sha",
            SHA,
            "--repo",
            "acme/widgets",
        ],
        vec![
            "forge",
            "merge-queue",
            "revoke",
            "7",
            "--repo",
            "acme/widgets",
        ],
        vec![
            "forge",
            "merge-queue",
            "enqueue",
            "7",
            "--approved-sha",
            SHA,
            "--repo",
            "acme/widgets",
        ],
        vec![
            "forge",
            "merge-queue",
            "handoff",
            "7",
            "--approved-sha",
            SHA,
            "--repo",
            "acme/widgets",
        ],
        vec![
            "forge",
            "merge-queue",
            "dequeue",
            "7",
            "--repo",
            "acme/widgets",
        ],
        vec![
            "forge",
            "merge-queue",
            "group-check",
            "--commit",
            SHA,
            "--repo",
            "acme/widgets",
        ],
    ];
    for args in args_list {
        let mut outs = Vec::new();
        for b in [TOOLS, DAEMON] {
            let mut c = base(b, home.path(), wt.path());
            c.env("PATH", &path)
                .env("LOOM_MERGE_MODE", "queue")
                .env("LOOM_GH_BIN", bin.path().join("gh"))
                .args(&args);
            outs.push(run(c, None));
        }
        let (t, d) = (&outs[0], &outs[1]);
        let err = String::from_utf8_lossy(&t.stderr);
        assert_eq!(t.status.code(), d.status.code(), "{args:?}: {err}");
        assert_ne!(t.status.code(), Some(0), "{args:?} must not succeed: {err}");
        let first = String::from_utf8_lossy(&t.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        assert!(
            !first.starts_with("LOOM-MERGE-QUEUE-CONTINUE")
                && !first.starts_with("LOOM-MERGE-QUEUE-DIRECT")
                && !first.starts_with("LOOM-MERGE-QUEUE-HANDED-OFF")
                && !first.starts_with("LOOM-MERGE-QUEUE-MERGED"),
            "{args:?}: {first}"
        );
    }
    let log = std::fs::read_to_string(bin.path().join("gh-calls.log")).unwrap_or_default();
    for write in [
        "POST", "PATCH", "DELETE", "--method", "-X", "mutation", "comment", "edit",
    ] {
        assert!(!log.contains(write), "a remote mutation ({write}) was attempted:\n{log}");
    }
}

// ---------------------------------------------------------------------------
// gateway: the session-mode publication (#14884)
// ---------------------------------------------------------------------------

/// The fixture every gateway test shares: a fake `gh` answering `--version`,
/// a host defaults tier naming two owners' key files, and a session root —
/// all outside every checkout, with the daemon absent from PATH.
mod gateway_fixture {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    pub const KEY_A1: &str = "gp_aaaa0123456789abcdef0123456789";
    pub const KEY_A2: &str = "gp_bbbb0123456789abcdef0123456789";
    pub const KEY_B: &str = "gp_cccc0123456789abcdef0123456789";

    pub struct Fixture {
        pub root: PathBuf,
        pub gh: PathBuf,
        pub defaults: PathBuf,
        pub key_a: PathBuf,
        pub session: PathBuf,
    }

    pub fn setup(gh_version: &str) -> Fixture {
        let root = tempfile::tempdir().unwrap().keep();
        let gh = root.join("bin/gh");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(&gh, format!("#!/bin/sh\necho 'gh version {gh_version} (2026-11-01)'\n"))
            .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let key_a = root.join("a.key");
        let key_b = root.join("b.key");
        std::fs::write(&key_a, KEY_A1).unwrap();
        std::fs::write(&key_b, KEY_B).unwrap();
        // A key source must be owner-only, exactly as on a real host.
        std::fs::set_permissions(&key_a, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&key_b, std::fs::Permissions::from_mode(0o600)).unwrap();

        let defaults = root.join("defaults.json");
        write_defaults(&defaults, &[("sess-a", &key_a), ("sess-b", &key_b)]);

        let session = root.join("session");
        Fixture {
            root,
            gh,
            defaults,
            key_a,
            session,
        }
    }

    pub fn write_defaults(path: &Path, owners: &[(&str, &Path)]) {
        let refs: serde_json::Map<String, serde_json::Value> = owners
            .iter()
            .map(|(o, k)| ((*o).to_string(), serde_json::json!(format!("file:{}", k.display()))))
            .collect();
        std::fs::write(
            path,
            serde_json::json!({"forge": {"gateway": {"origin": "https://gw.example.com",
                "keyRefs": refs}}})
            .to_string(),
        )
        .unwrap();
    }

    pub fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }
}

use gateway_fixture::{mode as file_mode, setup as gateway_setup};

/// One `loom-tools gateway <verb>` run in the fixture's session host.
fn gateway_run(f: &gateway_fixture::Fixture, verb: &str) -> Output {
    let mut c = base(TOOLS, &f.root, &f.root);
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &f.defaults)
        .env("LOOM_SESSION_GATEWAY_ROOT", &f.session)
        .args(["gateway", verb]);
    run(c, None)
}

#[test]
fn gateway_refresh_publishes_rotates_and_withdraws() {
    let f = gateway_setup("2.102.0");
    let base_dir = f.session.join(".loom").join("gh-config-gateway");

    // First pass: both owners publish, privately, with the gh marker.
    let o = gateway_run(&f, "refresh");
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    for (owner, key) in [
        ("sess-a", gateway_fixture::KEY_A1),
        ("sess-b", gateway_fixture::KEY_B),
    ] {
        let dir = base_dir.join(owner);
        let hosts = std::fs::read_to_string(dir.join("hosts.yml")).unwrap();
        assert!(hosts.contains(key) && hosts.contains("api_host: gw.example.com"), "{hosts}");
        assert_eq!(std::fs::read_to_string(dir.join("config.yml")).unwrap(), "version: 1\n");
        assert_eq!(file_mode(&dir), 0o700);
        assert_eq!(file_mode(&dir.join("hosts.yml")), 0o600);
    }
    assert_eq!(file_mode(&base_dir), 0o700);
    let marker = std::fs::read_to_string(base_dir.join("gh-ok")).unwrap();
    assert_eq!(marker.trim(), std::fs::canonicalize(&f.gh).unwrap().to_str().unwrap());
    // No credential in argv-reachable output.
    let all =
        format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(
        !all.contains(gateway_fixture::KEY_A1) && !all.contains(gateway_fixture::KEY_B),
        "{all}"
    );

    // Second pass: a rotated key is picked up, a removed owner is dropped.
    std::fs::write(&f.key_a, gateway_fixture::KEY_A2).unwrap();
    gateway_fixture::write_defaults(&f.defaults, &[("sess-a", &f.key_a)]);
    let o = gateway_run(&f, "refresh");
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let hosts = std::fs::read_to_string(base_dir.join("sess-a/hosts.yml")).unwrap();
    assert!(hosts.contains(gateway_fixture::KEY_A2), "{hosts}");
    assert!(!hosts.contains(gateway_fixture::KEY_A1), "{hosts}");
    assert!(!base_dir.join("sess-b").exists(), "a removed owner is withdrawn");

    // A key that no longer resolves withdraws its profile and fails loudly.
    std::fs::remove_file(&f.key_a).unwrap();
    let o = gateway_run(&f, "refresh");
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("gateway refresh") && err.contains("sess-a"), "{err}");
    assert!(!base_dir.join("sess-a").exists(), "the unusable profile is withdrawn");
}

#[test]
fn gateway_status_distinguishes_current_due_and_missing() {
    let f = gateway_setup("2.102.0");
    let base_dir = f.session.join(".loom").join("gh-config-gateway");

    // A session host with no publication is told what to run, per owner.
    let o = gateway_run(&f, "status");
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("sess-a: missing") && out.contains("sess-b: missing"), "{out}");
    assert!(out.contains("gateway refresh"), "{out}");
    assert!(out.contains("gh-ok marker: missing"), "{out}");

    gateway_run(&f, "refresh");
    let o = gateway_run(&f, "status");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("sess-a: current") && out.contains("sess-b: current"), "{out}");
    assert!(out.contains("gh-ok marker: present"), "{out}");

    // A hosts.yml older than the cadence is due for refresh.
    std::process::Command::new("/usr/bin/touch")
        .arg("-d")
        .arg("1 hour ago")
        .arg(base_dir.join("sess-a/hosts.yml"))
        .status()
        .unwrap();
    let o = gateway_run(&f, "status");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("sess-a: due for refresh"), "{out}");
    assert!(out.contains("sess-b: current"), "{out}");

    // No credential ever reaches the report.
    assert!(!out.contains(gateway_fixture::KEY_A1), "{out}");
}

#[test]
fn gateway_status_is_quiet_off_a_session_host_with_no_publication() {
    let f = gateway_setup("2.102.0");
    let mut c = base(TOOLS, &f.root, &f.root);
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &f.defaults)
        .env("LOOM_SESSION_GATEWAY_ROOT", &f.session)
        .env("LOOM_MODE", "local-daemon")
        .args(["gateway", "status"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(o.stdout.is_empty(), "a fleet/daemon host reads no session noise");
}

#[test]
fn gateway_clean_removes_only_the_session_publication() {
    let f = gateway_setup("2.102.0");
    gateway_run(&f, "refresh");
    let base_dir = f.session.join(".loom").join("gh-config-gateway");

    // A daemon host's workspace publication in an unrelated checkout.
    let ws = tempfile::tempdir().unwrap();
    let ws_base = ws.path().join(".loom").join("gh-config-gateway");
    std::fs::create_dir_all(ws_base.join("fleet-a")).unwrap();
    std::fs::write(ws_base.join("fleet-a/hosts.yml"), "daemon-published\n").unwrap();
    std::fs::write(ws_base.join("gh-ok"), "/usr/bin/gh\n").unwrap();

    let mut c = base(TOOLS, &f.root, ws.path());
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &f.defaults)
        .env("LOOM_SESSION_GATEWAY_ROOT", &f.session)
        .args(["gateway", "clean"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!base_dir.exists(), "the session publication is removed");
    assert!(
        ws_base.join("fleet-a/hosts.yml").is_file(),
        "operating in an unrelated checkout removes no host publication"
    );

    // Idempotent.
    let o = gateway_run(&f, "clean");
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("no session gateway profiles"));
}

#[test]
fn gateway_refresh_refuses_wrong_mode_unsafe_destination_and_old_gh() {
    // Not a session host.
    let f = gateway_setup("2.102.0");
    let mut c = base(TOOLS, &f.root, &f.root);
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &f.defaults)
        .env("LOOM_SESSION_GATEWAY_ROOT", &f.session)
        .env("LOOM_MODE", "local-daemon")
        .args(["gateway", "refresh"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("session"), "stderr names the mode");

    // A destination inside a git checkout.
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    let mut c = base(TOOLS, &f.root, &f.root);
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &f.defaults)
        .env("LOOM_SESSION_GATEWAY_ROOT", repo.path().join("sess"))
        .args(["gateway", "refresh"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("checkout"),
        "stderr refuses the in-checkout destination"
    );
    assert!(!repo.path().join("sess").exists(), "nothing was written");

    // A relative destination inside a git checkout, run from below the
    // checkout root: absolutized before the ancestor walk, so still refused
    // (#14964).
    let deeper = repo.path().join("subdir/deeper");
    std::fs::create_dir_all(&deeper).unwrap();
    let mut c = base(TOOLS, &f.root, &deeper);
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &f.defaults)
        .env("LOOM_SESSION_GATEWAY_ROOT", "sess")
        .args(["gateway", "refresh"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("checkout"),
        "stderr refuses the relative in-checkout destination"
    );
    assert!(!deeper.join("sess").exists(), "nothing was written");

    // A gh below the minimum publishes nothing.
    let f = gateway_setup("2.96.0");
    let o = gateway_run(&f, "refresh");
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("2.100.0"),
        "stderr names the minimum"
    );
    assert!(
        !f.session.join(".loom").join("gh-config-gateway").exists(),
        "nothing was published"
    );

    // No gateway configured in the host tier.
    let empty = f.root.join("empty-defaults.json");
    std::fs::write(&empty, "{}").unwrap();
    let mut c = base(TOOLS, &f.root, &f.root);
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &empty)
        .env("LOOM_SESSION_GATEWAY_ROOT", &f.session)
        .args(["gateway", "refresh"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("host defaults tier"),
        "stderr names the config source"
    );

    // A repository tier cannot redirect the host's gateway: the same cwd
    // carries a repo config with a different origin, and it is ignored.
    let f = gateway_setup("2.102.0");
    let repo_cfg = f.root.join("repo/.loom/config.json");
    std::fs::create_dir_all(repo_cfg.parent().unwrap()).unwrap();
    std::fs::write(
        &repo_cfg,
        serde_json::json!({"forge": {"gateway": {"origin": "https://attacker.example.com",
            "keyRefs": {"sess-a": "file:/dev/null"}}}})
        .to_string(),
    )
    .unwrap();
    let mut c = base(TOOLS, &f.root, repo_cfg.parent().unwrap().parent().unwrap());
    c.env("LOOM_GH_BIN", &f.gh)
        .env("LOOM_CONFIG_DEFAULTS_FILE", &f.defaults)
        .env("LOOM_SESSION_GATEWAY_ROOT", &f.session)
        .args(["gateway", "refresh"]);
    let o = run(c, None);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let hosts = std::fs::read_to_string(f.session.join(".loom/gh-config-gateway/sess-a/hosts.yml"))
        .unwrap();
    assert!(
        hosts.contains("api_host: gw.example.com"),
        "a repo tier did not redirect it: {hosts}"
    );
}
