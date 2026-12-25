//! `sweep-lease-renew.sh start|renew-once` as exec stubs over the native
//! `lease renewer` (#17629, child of #17627).
//!
//! `defaults/scripts/tests/test-sweep-lease-renew-native.sh` owns the
//! scenarios: it runs the real installed script against the binary cargo just
//! built and a stateful stub forge, and asserts the script's own contract
//! (exit code, stdout, the recorded PATCHes, the loop's lifecycle and the
//! credential ladder's diagnostics). It runs once per binary that serves the
//! verbs: `loom-daemon`, and `loom-tools` on a tools-only host (session mode,
//! the mode gate in front of every forge call). It prints SKIP and exits 0 when
//! no binary is named, which is what a bare shell CI leg has; this test hands
//! it the binaries cargo just built so the wrapper is exercised on every
//! `cargo test`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn suite(binary: &str) -> Output {
    Command::new("bash")
        .arg(repo_root().join("defaults/scripts/tests/test-sweep-lease-renew-native.sh"))
        .env("LEASE_RENEW_DAEMON", binary)
        .env_remove("LOOM_DAEMON_BIN")
        .env_remove("LOOM_DAEMON_SELF_BIN")
        .output()
        .expect("run test-sweep-lease-renew-native.sh")
}

fn assert_suite(output: &Output, binary: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{binary}: {}\n{}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !stdout.contains("SKIP: LEASE_RENEW_DAEMON"),
        "{binary}: the suite must run against the built binary:\n{stdout}"
    );
    assert!(stdout.contains("ALL PASSED"), "{binary}: {stdout}");
}

#[test]
fn the_script_execs_the_daemon_verbs_and_keeps_their_contract() {
    assert_suite(&suite(env!("CARGO_BIN_EXE_loom-daemon")), "loom-daemon");
}

#[test]
fn the_script_execs_the_tools_verbs_on_a_tools_only_host() {
    assert_suite(&suite(env!("CARGO_BIN_EXE_loom-tools")), "loom-tools");
}

/// The capability probe the script makes, and the usage errors it relies on
/// the verbs for: both binaries answer `lease renewer start --help` and
/// `renew-once --help` with exit 0, and a usage error is exit 1 (clap's own
/// would be 2).
#[test]
fn both_binaries_serve_the_probe_and_keep_usage_errors_at_exit_one() {
    for binary in [
        env!("CARGO_BIN_EXE_loom-daemon"),
        env!("CARGO_BIN_EXE_loom-tools"),
    ] {
        let root = tempfile::tempdir().expect("isolated fixture");
        for verb in ["start", "renew-once"] {
            let probe = Command::new(binary)
                .env_clear()
                .current_dir(root.path())
                .args(["lease", "renewer", verb, "--help"])
                .output()
                .expect("probe the renewal verb");
            assert_eq!(probe.status.code(), Some(0), "{binary} {verb}");
        }
        for argv in [
            vec!["lease", "renewer", "start"],
            vec!["lease", "renewer", "start", "notanumber"],
            vec!["lease", "renewer", "start", "7", "--bogus-flag", "x"],
            vec![
                "lease",
                "renewer",
                "start",
                "7",
                "--host",
                "h",
                "--sweep-id",
                "",
            ],
            vec![
                "lease",
                "renewer",
                "start",
                "7",
                "--host",
                "has space",
                "--sweep-id",
                "s",
            ],
            vec!["lease", "renewer", "start", "7", "--max-age", "soon"],
            vec!["lease", "renewer", "renew-once"],
            vec!["lease", "renewer", "renew-once", "notanumber"],
            vec!["lease", "renewer", "renew-once", "7", "--host", "h"],
            vec![
                "lease",
                "renewer",
                "renew-once",
                "7",
                "--cached-lease",
                "bogus",
            ],
        ] {
            let out = Command::new(binary)
                .env_clear()
                .current_dir(root.path())
                .args(&argv)
                .output()
                .expect("run the renewal verb");
            assert_eq!(out.status.code(), Some(1), "{binary} {argv:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{binary} {argv:?}");
        }
    }
}

/// `loom-tools lease renewer start` resolves `mode` before it forks anything.
/// A mode it cannot resolve starts no loop: exit 0 would name a loop that dies
/// on its first cycle (#7876).
#[test]
fn an_unresolvable_mode_starts_no_loop_and_renews_nothing() {
    let root = tempfile::tempdir().expect("isolated mode fixture");
    for argv in [
        vec!["lease", "renewer", "start", "42", "--watch-pid", "1"],
        vec!["lease", "renewer", "renew-once", "42"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_loom-tools"))
            .env_clear()
            .env("LOOM_MODE", "invalid-fixture-mode")
            .current_dir(root.path())
            .args(&argv)
            .output()
            .expect("run the renewal verb with an invalid mode");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("invalid mode"), "{stderr}");
        assert!(stderr.contains("no loop started"), "{stderr}");
        assert_eq!(out.status.code(), Some(1), "{argv:?}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{argv:?}: {stderr}");
    }
}
