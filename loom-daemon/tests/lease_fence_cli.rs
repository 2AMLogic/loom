//! `sweep-lease-fence.sh check` as an exec stub over the native `lease fence`
//! (#17630, child of #17627).
//!
//! `defaults/scripts/tests/test-sweep-lease-fence-native.sh` owns the
//! scenarios: it runs the real installed script against the binary cargo just
//! built, a stub forge and a local bare origin, and asserts the script's own
//! contract (every exit code, the diagnostics and the final `VERDICT` line).
//! It runs once per binary that serves the verb: `loom-daemon`, and
//! `loom-tools` on a tools-only host (session mode, the mode gate in front of
//! the forge read). It prints SKIP and exits 0 when no binary is named, which
//! is what a bare shell CI leg has; this test hands it the binaries cargo just
//! built so the wrapper is exercised on every `cargo test`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn suite(binary: &str) -> Output {
    Command::new("bash")
        .arg(repo_root().join("defaults/scripts/tests/test-sweep-lease-fence-native.sh"))
        .env("LEASE_FENCE_DAEMON", binary)
        .env_remove("LOOM_DAEMON_BIN")
        .env_remove("LOOM_DAEMON_SELF_BIN")
        .output()
        .expect("run test-sweep-lease-fence-native.sh")
}

fn assert_suite(output: &Output, binary: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{binary}: {}\n{}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    // Only the suite's own skip line counts as having skipped.
    assert!(
        !stdout.contains("SKIP: LEASE_FENCE_DAEMON"),
        "{binary}: the suite must run against the built binary:\n{stdout}"
    );
    assert!(stdout.contains("ALL PASSED"), "{binary}: {stdout}");
}

#[test]
fn the_script_execs_the_daemon_verb_and_keeps_its_contract() {
    assert_suite(&suite(env!("CARGO_BIN_EXE_loom-daemon")), "loom-daemon");
}

#[test]
fn the_script_execs_the_tools_verb_on_a_tools_only_host() {
    assert_suite(&suite(env!("CARGO_BIN_EXE_loom-tools")), "loom-tools");
}

/// The capability probe the script makes, and the usage errors it relies on
/// the verb for: both binaries answer `lease fence --help` with exit 0, and a
/// usage error is exit 1 (clap's own would be 2) with nothing on stdout.
#[test]
fn both_binaries_serve_the_probe_and_keep_usage_errors_at_exit_one() {
    for binary in [
        env!("CARGO_BIN_EXE_loom-daemon"),
        env!("CARGO_BIN_EXE_loom-tools"),
    ] {
        let root = tempfile::tempdir().expect("isolated fixture");
        let probe = Command::new(binary)
            .env_clear()
            .current_dir(root.path())
            .args(["lease", "fence", "--help"])
            .output()
            .expect("probe lease fence --help");
        assert_eq!(probe.status.code(), Some(0), "{binary}");

        for argv in [
            vec!["lease", "fence"],
            vec!["lease", "fence", "notanumber"],
            vec!["lease", "fence", "7", "--bogus-flag", "x"],
            vec!["lease", "fence", "7", "--ttl-minutes", "abc"],
            vec!["lease", "fence", "7", "--ttl-minutes", ""],
            vec!["lease", "fence", "7", "--host"],
            vec!["lease", "fence", "--host", "worker", "7"],
        ] {
            let out = Command::new(binary)
                .env_clear()
                .current_dir(root.path())
                .args(&argv)
                .output()
                .expect("run lease fence");
            assert_eq!(out.status.code(), Some(1), "{binary} {argv:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{binary} {argv:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("ERROR: check"),
                "{binary} {argv:?}"
            );
        }
    }
}

/// The verb's exit contract, straight through the binary, in a directory that
/// is not a repository: an origin that cannot be asked fails CLOSED (`5`, the
/// collision answer) while an unreadable listing fails open on the lease leg,
/// one `VERDICT:` line last and nothing on stdout; a refused `--branch` name
/// is `6`.
#[test]
fn the_verb_s_own_exit_codes_and_verdict_line() {
    let binary = env!("CARGO_BIN_EXE_loom-daemon");
    let root = tempfile::tempdir().expect("isolated fixture");
    let run = |args: &[&str]| {
        Command::new(binary)
            .env_clear()
            .current_dir(root.path())
            .args(["lease", "fence"])
            .args(args)
            .output()
            .expect("run lease fence")
    };
    let out = run(&["7", "--host", "worker"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert!(
        stderr.contains("could not fetch comments"),
        "an unreadable listing fails open: {stderr}"
    );
    assert!(stderr.contains("ABORT: BRANCH_COLLISION"), "{stderr}");
    assert!(
        stderr
            .trim_end()
            .ends_with("VERDICT: issue #7 branch-exit=5 (feature/issue-7) lease-exit=0"),
        "{stderr}"
    );

    let out = run(&["7", "--host", "worker", "--branch", "--upload-pack=/tmp/x"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(6), "{stderr}");
    assert!(stderr.contains("ABORT: BRANCH_PROBE_UNAVAILABLE"), "{stderr}");
    assert!(
        stderr
            .trim_end()
            .ends_with("VERDICT: issue #7 branch-exit=6 (--upload-pack=/tmp/x) lease-exit=0"),
        "{stderr}"
    );
}

/// `loom-tools lease fence` resolves `mode` before its lease read reaches the
/// forge. A mode it cannot resolve must neither pass the fence outright (the
/// branch leg has its own, fail-closed answer) nor alias the generic error
/// exit: the lease leg fails open, naming why, and the branch leg decides.
#[test]
fn an_unresolvable_mode_fails_the_lease_leg_open_and_lets_the_branch_leg_decide() {
    let binary = env!("CARGO_BIN_EXE_loom-tools");
    let root = tempfile::tempdir().expect("isolated mode fixture");
    let run = |args: &[&str]| {
        Command::new(binary)
            .env_clear()
            .env("LOOM_MODE", "invalid-fixture-mode")
            .current_dir(root.path())
            .args(["lease", "fence"])
            .args(args)
            .output()
            .expect("run lease fence with invalid mode")
    };
    // An origin that cannot be asked: the fail-closed collision stands.
    let out = run(&["42", "--host", "worker"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("invalid mode"), "{stderr}");
    assert!(stderr.contains("could not be read"), "{stderr}");
    assert!(stderr.contains("failing open"), "{stderr}");
    assert!(stderr.contains("ABORT: BRANCH_COLLISION"), "{stderr}");
    assert_eq!(out.status.code(), Some(5), "{stderr}");
    assert!(
        stderr
            .trim_end()
            .ends_with("VERDICT: issue #42 branch-exit=5 (feature/issue-42) lease-exit=0"),
        "{stderr}"
    );
    // A refused branch name is the probe's own answer, 6.
    let out = run(&["42", "--host", "worker", "--branch", "-x"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ABORT: BRANCH_PROBE_UNAVAILABLE"), "{stderr}");
    assert_eq!(out.status.code(), Some(6), "{stderr}");
    // A usage error keeps exit 1 without resolving anything.
    let out = run(&["notanumber"]);
    assert_eq!(out.status.code(), Some(1));
}
