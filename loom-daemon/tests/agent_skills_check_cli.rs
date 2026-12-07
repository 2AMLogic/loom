//! End-to-end CLI coverage for `loom-daemon generate-agent-skills --check`
//! (issue #17202).
//!
//! The gate must go red on an orphaned `loom-<name>/SKILL.md` — a committed
//! mirror whose role doc no longer exists — not only on a stale or missing
//! file. Before #17202 the check iterated the generated set alone, so a
//! retired role left its mirror behind with CI green.
//!
//! Exercised as a subprocess so the exit status and the `ORPHAN:` line CI
//! reads are the real ones — see `tests/tokens_unblock_cli.rs` for the
//! established pattern in this crate.

use std::path::Path;
use std::process::{Command, Output};

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// A `root/defaults/` tree holding exactly one role (`builder`) whose
/// committed mirror is in sync — the generator itself writes it, so the
/// fixture never re-encodes the rendered content.
fn seed_in_sync(root: &Path) {
    let defaults = root.join("defaults");
    write(&defaults.join("roles/builder.md"), "symlink-placeholder");
    write(
        &defaults.join(".claude/commands/loom/builder.md"),
        "# Development Worker\n\nYou are a skilled software engineer.\n",
    );
    let status = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args([
            "generate-agent-skills",
            "--defaults",
            defaults.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "seeding with the generator failed: {status:?}");
}

fn run_check(root: &Path) -> Output {
    let defaults = root.join("defaults");
    Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args([
            "generate-agent-skills",
            "--check",
            "--defaults",
            defaults.to_str().unwrap(),
        ])
        .output()
        .unwrap()
}

fn describe(out: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The in-sync case keeps its `OK` and exit 0 — the orphan pass adds no
/// false positive when the committed set is exactly the generated set.
#[test]
fn check_passes_when_the_committed_set_is_the_generated_set() {
    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());

    let out = run_check(tmp.path());

    assert!(out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("generate-agent-skills: OK"), "{stdout}");
}

/// #17202: a `loom-gone/SKILL.md` with no `roles/gone.md` fails the check,
/// is named on its own `ORPHAN:` line, and does not drag the in-sync skill
/// into the report.
#[test]
fn check_fails_and_names_an_orphaned_skill() {
    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());
    let orphan = tmp
        .path()
        .join("defaults/.agents/skills/loom-gone/SKILL.md");
    write(&orphan, "<!-- loom-managed-skill -->\na mirror whose role doc was retired\n");

    let out = run_check(tmp.path());

    assert!(!out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("ORPHAN: {}", orphan.display())), "{stdout}");
    assert!(!stdout.contains("loom-builder"), "in-sync skill reported: {stdout}");
}

/// An orphan and a missing mirror in the same tree are each reported on
/// their own line — the orphan pass adds to the forward pass rather than
/// replacing it, and both count toward the one failure.
#[test]
fn check_reports_an_orphan_and_a_missing_skill_together() {
    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());
    let defaults = tmp.path().join("defaults");
    std::fs::remove_file(defaults.join(".agents/skills/loom-builder/SKILL.md")).unwrap();
    let orphan = defaults.join(".agents/skills/loom-gone/SKILL.md");
    write(&orphan, "<!-- loom-managed-skill -->\ngone\n");

    let out = run_check(tmp.path());

    assert!(!out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("ORPHAN: {}", orphan.display())), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "MISSING: {}",
            defaults
                .join(".agents/skills/loom-builder/SKILL.md")
                .display()
        )),
        "{stdout}"
    );
    assert_eq!(stdout.lines().count(), 2, "{stdout}");
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
