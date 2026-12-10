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

#[cfg(unix)]
#[test]
fn regeneration_preserves_linked_skills_references_and_files() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());
    let defaults = tmp.path().join("defaults");
    let skills = defaults.join(".agents/skills");
    let shared = tmp.path().join("shared");
    let marked = "<!-- loom-managed-skill -->\\nshared copy\\n";
    write(&shared.join("SKILL.md"), marked);
    write(&shared.join("references/shared.md"), marked);

    symlink(&shared, skills.join("loom-linked")).unwrap();
    let local = skills.join("loom-local");
    std::fs::create_dir(&local).unwrap();
    symlink(shared.join("SKILL.md"), local.join("SKILL.md")).unwrap();
    symlink(shared.join("references"), local.join("references")).unwrap();
    let refs = skills.join("loom-builder/references");
    std::fs::create_dir(&refs).unwrap();
    symlink(shared.join("references/shared.md"), refs.join("linked.md")).unwrap();
    write(&refs.join("retired.md"), marked);
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .arg("generate-agent-skills")
            .arg("--defaults")
            .arg(&defaults)
            .output()
            .unwrap()
    };

    let out = run();
    assert!(out.status.success(), "{}", describe(&out));
    assert!(!refs.join("retired.md").exists());
    assert!(local.join("SKILL.md").is_symlink());
    assert!(refs.join("linked.md").is_symlink());
    assert_eq!(std::fs::read_to_string(shared.join("SKILL.md")).unwrap(), marked);
    assert_eq!(std::fs::read_to_string(shared.join("references/shared.md")).unwrap(), marked);

    // An expected output through a linked ancestor must also be protected.
    std::fs::rename(&skills, tmp.path().join("shared-skills")).unwrap();
    symlink(tmp.path().join("shared-skills"), &skills).unwrap();
    let out = run();
    assert!(!out.status.success(), "{}", describe(&out));
}

#[test]
fn guide_work_log_and_plan_examples_parse_as_shipped() {
    let refs = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../defaults/.agents/skills/loom-guide/references");
    let bash = regex::Regex::new(r"(?ms)^```bash\\n(.*?)^```$").unwrap();
    let mut saw_update = false;
    for entry in std::fs::read_dir(refs).unwrap() {
        let file = entry.unwrap().path();
        if !file
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("guide-documents")
        {
            continue;
        }
        let content = std::fs::read_to_string(&file).unwrap();
        for block in bash.captures_iter(&content) {
            let script = &block[1];
            saw_update |= script.contains("update_work_log() {");
            let out = Command::new("bash")
                .args(["-n", "-c", script])
                .output()
                .unwrap();
            assert!(out.status.success(), "{}: {}", file.display(), describe(&out));
        }
    }
    assert!(saw_update, "missing Guide work-log function");
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
