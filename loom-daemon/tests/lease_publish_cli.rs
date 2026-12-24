//! `sweep-lease-publish.sh publish` as an exec stub over the native
//! `lease publish` (#17628, child of #17627).
//!
//! `defaults/scripts/tests/test-sweep-lease-publish-native.sh` owns the
//! scenarios: it runs the real installed script against the binary cargo just
//! built and a stateful stub forge, and asserts the script's own contract
//! (exit code, the one-line stdout, the recorded POSTs and the loser's
//! DELETE). It runs once per binary that serves the verb: `loom-daemon`, and
//! `loom-tools` on a tools-only host (session mode, the mode gate in front of
//! every forge call). It prints SKIP and exits 0 when no binary is named, which
//! is what a bare shell CI leg has; this test hands it the binaries cargo just
//! built so the wrapper is exercised on every `cargo test`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn suite(binary: &str) -> Output {
    Command::new("bash")
        .arg(repo_root().join("defaults/scripts/tests/test-sweep-lease-publish-native.sh"))
        .env("LEASE_PUBLISH_DAEMON", binary)
        .env_remove("LOOM_DAEMON_BIN")
        .env_remove("LOOM_DAEMON_SELF_BIN")
        .output()
        .expect("run test-sweep-lease-publish-native.sh")
}

fn assert_suite(output: &Output, binary: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{binary}: {}\n{}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    // The publisher's own diagnostics say `SKIP:` on a refusal, so only the
    // suite's skip line counts as having skipped.
    assert!(
        !stdout.contains("SKIP: LEASE_PUBLISH_DAEMON"),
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
/// the verb for: both binaries answer `lease publish --help` with exit 0, and
/// a usage error is exit 1 (clap's own would be 2).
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
            .args(["lease", "publish", "--help"])
            .output()
            .expect("probe lease publish --help");
        assert_eq!(probe.status.code(), Some(0), "{binary}");

        for argv in [
            vec!["lease", "publish"],
            vec!["lease", "publish", "notanumber"],
            vec!["lease", "publish", "7", "--bogus-flag", "x"],
            vec!["lease", "publish", "7", "--ttl-minutes", "abc"],
            vec!["lease", "publish", "--host", "worker", "7"],
            vec!["lease", "publish", "7", "--sweep-id", "has space"],
        ] {
            let out = Command::new(binary)
                .env_clear()
                .current_dir(root.path())
                .args(&argv)
                .output()
                .expect("run lease publish");
            assert_eq!(out.status.code(), Some(1), "{binary} {argv:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{binary} {argv:?}");
        }
    }
}

/// `loom-tools lease publish` resolves `mode` before it reaches the forge. A
/// mode it cannot resolve publishes nothing and reports the failure (exit 2,
/// empty stdout): exit 0 would name an identity the caller would renew.
#[test]
fn an_unresolvable_mode_publishes_nothing_and_reports_failure() {
    let root = tempfile::tempdir().expect("isolated mode fixture");
    for strict in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loom-tools"));
        command
            .env_clear()
            .env("LOOM_MODE", "invalid-fixture-mode")
            .current_dir(root.path())
            .args(["lease", "publish", "42", "--sweep-id", "sweep-fixture"]);
        if strict {
            command.arg("--require-ownership");
        }
        let out = command
            .output()
            .expect("run lease publish with invalid mode");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("invalid mode"), "{stderr}");
        assert!(stderr.contains("nothing published"), "{stderr}");
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{stderr}");
    }
}
