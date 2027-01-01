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

fn run_generator(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .arg("generate-agent-skills")
        .args(args)
        .arg("--defaults")
        .arg(root.join("defaults"))
        .output()
        .unwrap()
}

fn run_check(root: &Path) -> Output {
    run_generator(root, &["--check"])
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
    write(&orphan, "---\nname: loom-gone\n---\n<!-- loom-managed-skill -->\nretired\n");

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
    write(&orphan, "---\nname: loom-gone\n---\n<!-- loom-managed-skill -->\ngone\n");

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

#[test]
fn empty_or_reference_only_sources_cannot_retire_installed_skills() {
    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());
    let defaults = tmp.path().join("defaults");
    let skill = defaults.join(".agents/skills/loom-builder");
    let entry = skill.join("SKILL.md");
    let original = std::fs::read_to_string(&entry).unwrap();
    let reference = skill.join("references/builder-pr.md");
    let marked = "<!-- loom-managed-skill -->\nold reference\n";
    write(&reference, marked);
    let local_note = skill.join("references/local.md");
    write(&local_note, "kept local note\n");
    std::fs::remove_file(defaults.join("roles/builder.md")).unwrap();
    std::fs::remove_file(defaults.join(".claude/commands/loom/builder.md")).unwrap();

    for reference_only in [false, true] {
        if reference_only {
            write(
                &defaults.join(".claude/commands/loom/builder-pr.md"),
                "---\ndisable-model-invocation: true\n---\n# Builder PR\n",
            );
        }
        for args in [&[][..], &["--check"][..]] {
            let out = run_generator(tmp.path(), args);
            assert!(!out.status.success(), "{}", describe(&out));
            assert!(describe(&out).contains("no invocable agent skills"), "{}", describe(&out));
            assert_eq!(std::fs::read_to_string(&entry).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&reference).unwrap(), marked);
        }
    }

    // A valid set with a different active skill still authorizes retirement.
    write(&defaults.join(".claude/commands/loom/judge.md"), "# Judge\n\nReviews PRs.\n");
    let out = run_generator(tmp.path(), &[]);
    assert!(out.status.success(), "{}", describe(&out));
    assert!(!entry.exists());
    assert!(!reference.exists());
    assert_eq!(std::fs::read_to_string(local_note).unwrap(), "kept local note\n");
}

/// #17962: the orphan pass removes a file only when it is proven generated by
/// position. An orphan `SKILL.md` or `references/` page that merely quotes the
/// marker -- in a fence, mid-line, bare on line 1, or after an unclosed `---`
/// -- is kept; a genuine one, CRLF included, still goes.
#[test]
fn an_orphan_that_only_quotes_the_marker_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());
    let defaults = tmp.path().join("defaults");
    let skill = defaults.join(".agents/skills/loom-builder");
    let marker = "<!-- loom-managed-skill -->";
    let kept = [
        (skill.join("references/fenced.md"), format!("# Notes\n\n```\n{marker}\n```\n")),
        (skill.join("references/midline.md"), format!("see {marker} here\n")),
        (skill.join("references/indented.md"), format!("  {marker}\n")),
        (skill.join("references/SKILL.md"), format!("---\nname: mine\n---\n{marker}\n")),
        (
            defaults.join(".agents/skills/loom-gone/SKILL.md"),
            format!("---\nname: loom-gone\n---\n# Mine\n\n```\n{marker}\n```\n"),
        ),
        (
            defaults.join(".agents/skills/loom-bare/SKILL.md"),
            format!("{marker}\n# Mine\n"),
        ),
        (
            defaults.join(".agents/skills/loom-unclosed/SKILL.md"),
            format!("---\n{marker}\n# Mine\n"),
        ),
    ];
    let gone = [
        (skill.join("references/old.md"), format!("{marker}\nold reference\n")),
        (
            defaults.join(".agents/skills/loom-crlf/SKILL.md"),
            format!("---\r\nname: loom-crlf\r\n---\r\n{marker}\r\nold\r\n"),
        ),
    ];
    for (path, text) in kept.iter().chain(&gone) {
        write(path, text);
    }

    let out = run_generator(tmp.path(), &[]);
    assert!(out.status.success(), "{}", describe(&out));
    for (path, text) in &kept {
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            *text,
            "{} kept byte-for-byte",
            path.display()
        );
    }
    for (path, _) in &gone {
        assert!(!path.exists(), "{} should have been removed as an orphan", path.display());
    }
}

#[test]
fn equivalent_shared_links_survive_regeneration_and_check() {
    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());
    let defaults = tmp.path().join("defaults");
    let commands = defaults.join(".claude/commands/loom");
    write(
        &commands.join("shared-notes.md"),
        "---\ndisable-model-invocation: true\n---\n# Notes\n\n## Evidence\n",
    );
    let skill = defaults.join(".agents/skills/loom-builder");
    let target = skill.join("references/shared-notes.md");
    for link in [
        "[Notes](shared-notes.md#evidence)",
        "[Notes](./shared-notes.md#evidence)",
        "[Notes](<./shared-notes.md#evidence>)",
        "[Notes](./shared-notes.md#evidence \"title\")",
        "[Notes](<./shared-notes.md#evidence> \"title\")",
        "[Notes](./shared&#45;notes.md#evidence)",
        "[Notes][details]\n\n[details]: <./shared-notes.md#evidence> \"title\"",
    ] {
        write(&commands.join("builder.md"), &format!("# Builder\n\nRead {link}\n"));
        let out = run_generator(tmp.path(), &[]);
        assert!(out.status.success(), "{link}: {}", describe(&out));
        let generated = std::fs::read_to_string(skill.join("SKILL.md")).unwrap();
        let (dest, title) = pulldown_cmark::Parser::new_ext(
            &generated,
            pulldown_cmark::Options::ENABLE_YAML_STYLE_METADATA_BLOCKS,
        )
        .find_map(|event| match event {
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link {
                dest_url, title, ..
            }) => Some((dest_url, title)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no link for {link}: {generated}"));
        assert_eq!(dest.as_ref(), "./references/shared-notes.md#evidence", "{link}");
        assert_eq!(title.as_ref(), if link.contains("title") { "title" } else { "" });
        assert!(std::fs::read_to_string(&target)
            .unwrap()
            .contains("## Evidence"));
        let out = run_check(tmp.path());
        assert!(out.status.success(), "{link}: {}", describe(&out));
    }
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
    let marked = "<!-- loom-managed-skill -->\nshared copy\n";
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
fn guide_skill_omits_retired_living_docs() {
    let defaults = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let guide_dir = defaults.join(".agents/skills/loom-guide");
    let skill_md = std::fs::read_to_string(guide_dir.join("SKILL.md")).unwrap();
    assert!(
        !skill_md.contains("guide-documents") && !skill_md.contains("Document Maintenance"),
        "loom-guide/SKILL.md still mentions retired living-document maintenance"
    );

    let mut ref_names = Vec::new();
    for entry in std::fs::read_dir(guide_dir.join("references")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with("guide-documents"),
            "retired guide-documents reference still present: {name}"
        );
        ref_names.push(name);
    }
    assert!(
        ref_names.iter().any(|n| n == "guide-unblocking.md"),
        "expected active loom-guide references to remain present, got {ref_names:?}"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args(["generate-agent-skills", "--check", "--defaults"])
        .arg(&defaults)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", describe(&out));
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;

/// #17962: the write path keeps a consumer's note, so the check that follows
/// must not call it an orphan to `git rm`.
#[test]
fn generate_then_check_does_not_tell_the_user_to_delete_a_kept_note() {
    let tmp = tempfile::tempdir().unwrap();
    seed_in_sync(tmp.path());
    let note = tmp
        .path()
        .join("defaults/.agents/skills/loom-builder/references/consumer-note.md");
    let body = "my note\n```\n<!-- loom-managed-skill -->\n```\n";
    write(&note, body);

    let generate = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args(["generate-agent-skills", "--defaults"])
        .arg(tmp.path().join("defaults"))
        .output()
        .unwrap();
    assert!(generate.status.success(), "{}", describe(&generate));
    let out = run_check(tmp.path());

    assert!(!out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("UNOWNED: {}", note.display())), "{stdout}");
    assert!(!stdout.contains("ORPHAN:"), "{stdout}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("to keep its contents"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), body);
}
