//! A host-native launch's own `TMPDIR` (issue #18035), driven through the real
//! `spawn-worker` path.
#![cfg(unix)]
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "support/worker_cli.rs"]
mod worker_cli;
use worker_cli::fixture;

fn launch(root: &Path, extra: &[(&str, &str)]) -> (String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    command
        .args(["spawn-worker", "--", "-p", "hello"])
        .current_dir(root)
        .env("LOOM_WORKSPACE", root)
        .env("LOOM_RUNTIME", "opencode")
        .env_remove("LOOM_ROLE")
        .env_remove("LOOM_MODEL")
        .env_remove("LOOM_MODEL_PROFILE")
        .env_remove("LOOM_RUNTIME_PREFERENCE_MARKER")
        .env_remove("LOOM_SPAWN_CONTAINERIZED")
        .env_remove("LOOM_DAEMON_LOG")
        // This test may itself run inside a step.
        .env_remove("LOOM_STEP_SCRATCH_DIR")
        .env_remove("LOOM_HOST_TMPDIR")
        // A base of its own, which the checkout is not inside.
        .env("TMPDIR", root.parent().unwrap().join("host-tmp"))
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env("LOOM_SHARED_API_KEYS_DIR", "")
        .env("LOOM_LISTING_CACHE_DIR", root.join(".loom-etag-cache"))
        .env(
            "LOOM_NATIVE_GUARD_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks"),
        )
        .env("LOOM_NATIVE_TOOLS_DIR", fixture().parent().unwrap().join("state"))
        .env_remove("LOOM_NATIVE_AUTH_FILE")
        .env("LOOM_OPENCODE_BIN", fixture())
        .env("FIXTURE_VERSION", "1.18.31")
        .env_remove("FIXTURE_VERSION_EXIT")
        .env("FIXTURE_MKTEMP", "1");
    for (key, value) in extra {
        command.env(key, value);
    }
    let out = command.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn value<'a>(stdout: &'a str, key: &str) -> &'a str {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .unwrap_or_else(|| panic!("no {key} line: {stdout}"))
}

/// A checkout one level inside a tempdir, so the scratch root beside it is
/// inside the tempdir too.
fn checkout() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let root = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::create_dir(root.parent().unwrap().join("host-tmp")).unwrap();
    (tmp, root)
}

#[test]
fn a_mktemp_run_by_the_step_lands_in_the_steps_own_tmpdir() {
    let (_tmp, root) = checkout();
    let (first, log) = launch(&root, &[]);
    let tmpdir = PathBuf::from(value(&first, "tmpdir="));
    // A short name (#13935) for a directory beside the checkout.
    assert!(tmpdir.starts_with("/tmp/loom-st") && tmpdir.as_os_str().len() <= 35);
    let scratch_root = root.parent().unwrap().join(".loom-step-tmp/repo");
    let real = tmpdir.canonicalize().unwrap();
    assert!(real.starts_with(&scratch_root), "{}", real.display());
    let made = Path::new(value(&first, "mktemp="));
    assert_eq!(made.parent(), Some(tmpdir.as_path()), "{first}");
    assert!(made.canonicalize().unwrap().starts_with(&real));
    assert!(log.contains("# LOOM_STEP_TMPDIR "), "{log}");
    // Host-wide state does not move under it.
    let host_log = root
        .parent()
        .unwrap()
        .join("host-tmp/loom-worker-isolation-");
    assert!(value(&first, "daemon_log=").starts_with(host_log.to_str().unwrap()), "{first}");

    let (second, _) = launch(&root, &[]);
    assert_ne!(value(&second, "tmpdir="), value(&first, "tmpdir="), "one per step");
    for stdout in [&first, &second] {
        let _ = std::fs::remove_file(value(stdout, "tmpdir="));
    }
}

#[test]
fn a_contained_re_entry_keeps_the_tmpdir_it_has() {
    let (_tmp, root) = checkout();
    let (stdout, _) = launch(&root, &[("LOOM_SPAWN_CONTAINERIZED", "1")]);
    assert_eq!(Path::new(value(&stdout, "tmpdir=")), root.parent().unwrap().join("host-tmp"));
    assert!(!root.parent().unwrap().join(".loom-step-tmp").exists());
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
