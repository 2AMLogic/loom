//! Older Guide prompts capture stdout as data and pipe the rendered plan to
//! the daemon. Exercise the real CLI while those prompts are still deployed.

use std::process::Command;

const DAEMON: &str = env!("CARGO_BIN_EXE_loom-daemon");

// Keep the guarded PATH. Inheriting a worker's gateway profile would cause
// a separate `gh --version` probe at startup, before the Guide verb runs.
fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_remove("LOOM_GH_GATEWAY_DIR");
    cmd
}

#[test]
fn retired_guide_verbs_leave_the_worktree_and_stdout_empty() {
    let docs = tempfile::tempdir().unwrap();
    for args in [
        "work-plan-region",
        "work-plan-receipt record --outcome current --render-hash 0123456789ab",
        "work-plan-receipt record --outcome current",
        "work-plan-receipt reset",
        "work-plan-receipt read --field receipt",
        "work-plan-splice",
        "create-docs-pr",
    ] {
        let out = command(DAEMON)
            .arg("guide")
            .args(args.split_whitespace())
            .arg("--docs-worktree")
            .arg(docs.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args}: {out:?}");
        assert!(out.stdout.is_empty(), "{args}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("retired"), "{args}: {out:?}");
        assert_eq!(docs.path().read_dir().unwrap().count(), 0, "{args}");
    }
}

#[test]
fn retired_splice_drains_the_pipeline_and_reports_current() {
    let docs = tempfile::tempdir().unwrap();
    let plan = docs.path().join("WORK_PLAN.md");
    std::fs::write(&plan, "original\n").unwrap();
    for flags in [&["--if-changed"][..], &["--if-changed", "--check"]] {
        // Exceed the pipe buffer so an early exit fails the producer under
        // pipefail. The caller interprets anything but `current` as a hash.
        let out = command("bash")
            .args([
                "-o",
                "pipefail",
                "-c",
                r#"printf '%1048576s\n' plan | "$@""#,
                "splice",
            ])
            .arg(DAEMON)
            .args(["guide", "work-plan-splice", "--docs-worktree"])
            .arg(docs.path())
            .args(flags)
            .output()
            .unwrap();
        assert!(out.status.success(), "{flags:?}: {out:?}");
        assert_eq!(out.stdout, b"current\n", "{flags:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("retired"), "{out:?}");
        assert_eq!(std::fs::read_to_string(&plan).unwrap(), "original\n");
        assert_eq!(docs.path().read_dir().unwrap().count(), 1);
    }
}

// Fail this test binary on any spawn of the real `gh` (#10225).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
