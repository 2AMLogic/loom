//! Tests for the surfaces beyond the installer step (#10895), on temp
//! workspaces only: a small synthetic `defaults/` per case, plus guards that
//! read the real templates and retired list.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

use super::super::{materialize_with, resync_workspace_with, Payload, ResyncOutcome, Stamp};
use super::*;
use crate::install_compat::{Version, INSTALL_METADATA_PATH};

const META: &str = INSTALL_METADATA_PATH;

fn stamp() -> Stamp {
    Stamp {
        version: Version::parse("0.19.990").unwrap(),
        commit: Some("b".repeat(40)),
        requires_daemon: "0.19.772".to_string(),
        release_build: true,
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// The repo's real `defaults/` tree.
fn real_defaults() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults")
}

/// A `defaults/` tree with two generated skills, the single-file docs, a
/// retired list and both guide templates.
fn fake_defaults(root: &Path) -> PathBuf {
    let d = root.join("defaults");
    write(&d.join(".loom-README.md"), "readme\n");
    write(&d.join("pricing.json"), "{}\n");
    for role in ["builder", "judge"] {
        let body = format!("# {role}\n\nThe {role} role.\n");
        write(&d.join(format!("roles/{role}.md")), &body);
        write(&d.join(format!(".claude/commands/loom/{role}.md")), &body);
    }
    write(&d.join("scripts/a.sh"), "#!/bin/sh\n");
    write(&d.join(".claude/README.md"), "claude readme v2\n");
    write(&d.join(".github/CONFIGURATION.md"), "configuration v2\n");
    write(&d.join(".claude/biome.jsonc"), "{\"v\": 2}\n");
    write(
        &d.join(".loom-retired.list"),
        "# retired\nscripts/old.sh  # gone\nscripts/pinned.sh\nscripts/linked.sh\n\
         commands/loom/old.md\n../escape.sh\n",
    );
    write(&d.join(".loom/CLAUDE.md"), &guide_template("claude", 1));
    write(&d.join(".loom/AGENTS.md"), &guide_template("agents", 1));
    d
}

/// A guide template in the shipped shape (#16398): no placeholder, link
/// targets already relative to `.loom/`, so the installed file is the
/// template byte for byte.
fn guide_template(name: &str, rev: u32) -> String {
    format!(
        "# {name} guide rev {rev}\n\nSee [docs](docs/x.md) and \
         [config](../.github/CONFIGURATION.md).\n"
    )
}

fn generated_skill(defaults: &Path, name: &str) -> String {
    crate::agent_skills::generate_all(defaults)
        .unwrap()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap()
        .content
}

/// A workspace with every surface current for `defaults`.
/// A workspace with every surface equal to `defaults`', and a stamp whose
/// floor covers [`stamp`]'s, so a resync from it is an empty diff (#17974).
fn current_workspace(root: &Path, defaults: &Path) -> PathBuf {
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(
        &ws.join(META),
        "{\n  \"loom_version\": \"0.19.900\",\n  \"installed_files\": [],\n  \
         \"requires_daemon\": \"0.19.772\"\n}\n",
    );
    let mut report = crate::init::InitReport::default();
    crate::init::install_payload_files(&ws, defaults, &ws.join(".loom"), true, &mut report)
        .unwrap();
    for role in ["builder", "judge"] {
        let rel = format!(".claude/commands/loom/{role}.md");
        write(&ws.join(&rel), &read(&defaults.join(&rel)));
        write(
            &ws.join(format!(".agents/skills/loom-{role}/SKILL.md")),
            &generated_skill(defaults, role),
        );
    }
    for rel in [
        ".claude/README.md",
        ".github/CONFIGURATION.md",
        ".claude/biome.jsonc",
    ] {
        write(&ws.join(rel), &read(&defaults.join(rel)));
    }
    write(&ws.join(".loom/CLAUDE.md"), &guide_template("claude", 1));
    write(&ws.join(".loom/AGENTS.md"), &guide_template("agents", 1));
    // The root package.json stub must exist BEFORE the .gitignore refresh:
    // the stub's presence is what adds the #13898 pnpm-artifact entries to
    // the managed block, so seeding it after would leave the fixture's block
    // one refresh behind (the same ordering `initialize_workspace_with_mode`
    // guarantees on a real install).
    write(&ws.join("package.json"), "{\"name\": \"loom-workspace\", \"version\": \"1\"}\n");
    crate::init::update_gitignore(&ws).unwrap();
    // Repo-owned files no resync may touch.
    write(&ws.join(".loom/config.json"), "{\"repo\": true}\n");
    write(&ws.join("CLAUDE.md"), "**Loom Version**: 0.1\nrepo guide\n");
    write(&ws.join(".gitattributes"), "*.bin binary\n");
    ws
}

fn payload(defaults: &Path) -> Payload {
    Payload::from_defaults(defaults.to_path_buf(), stamp())
}

fn diff_paths(p: &Payload, ws: &Path) -> (Vec<String>, Vec<String>, Vec<String>) {
    let d = materialize_with(p, ws).unwrap();
    (d.added.clone(), d.changed.clone(), d.removed.clone())
}

fn empty() -> (Vec<String>, Vec<String>, Vec<String>) {
    (vec![], vec![], vec![])
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

/// Bytes and mtime of every file under `root`, mtimes first pinned to a
/// fixed past instant so any write shows.
fn freeze(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut files = Vec::new();
    walk(root, &mut files);
    for f in &files {
        fs::File::options()
            .write(true)
            .open(f)
            .unwrap()
            .set_modified(past)
            .unwrap();
    }
    snapshot(root)
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut files = Vec::new();
    walk(root, &mut files);
    files
        .into_iter()
        .map(|f| {
            let v = (fs::read(&f).unwrap(), fs::metadata(&f).unwrap().modified().unwrap());
            (f, v)
        })
        .collect()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let ft = entry.file_type().unwrap();
        if ft.is_dir() {
            walk(&entry.path(), out);
        } else if ft.is_file() {
            out.push(entry.path());
        }
    }
}

fn installed_files(ws: &Path) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(&read(&ws.join(META))).unwrap();
    v["installed_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_current_workspace_is_an_empty_diff_and_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let before = freeze(&ws);
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
    assert_eq!(
        resync_workspace_with(&payload(&defaults), &ws).unwrap(),
        ResyncOutcome::Unchanged
    );
    assert_eq!(before, snapshot(&ws));
}

#[test]
fn skills_are_marker_gated_backfilled_and_retired() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let skill = |n: &str| format!(".agents/skills/loom-{n}/SKILL.md");
    // Stale but Loom's: updated.
    let stale = generated_skill(&defaults, "builder").replace("The builder role.", "old");
    write(&ws.join(skill("builder")), &stale);
    // Absent: backfilled.
    fs::remove_file(ws.join(skill("judge"))).unwrap();
    // Marker-carrying, no longer generated: removed.
    write(
        &ws.join(skill("gone")),
        &format!("---\nname: loom-gone\n---\n{}\nold\n", crate::agent_skills::MARKER),
    );
    // Consumer-authored, at a `loom-` name and at another: never touched.
    write(&ws.join(skill("custom")), "my own skill\n");
    write(&ws.join(".agents/skills/notes/SKILL.md"), "not loom's\n");

    let p = payload(&defaults);
    let (added, changed, removed) = diff_paths(&p, &ws);
    assert_eq!(added, vec![skill("judge")]);
    assert_eq!(changed, vec![skill("builder")]);
    assert_eq!(removed, vec![skill("gone")]);

    let outcome = resync_workspace_with(&p, &ws).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    assert_eq!(read(&ws.join(skill("builder"))), generated_skill(&defaults, "builder"));
    assert_eq!(read(&ws.join(skill("judge"))), generated_skill(&defaults, "judge"));
    assert!(!ws.join(".agents/skills/loom-gone").exists());
    assert_eq!(read(&ws.join(skill("custom"))), "my own skill\n");
    assert_eq!(read(&ws.join(".agents/skills/notes/SKILL.md")), "not loom's\n");
    // The backfilled and updated skills are now Loom's to retire later.
    let listed = installed_files(&ws);
    assert!(
        listed.contains(&skill("judge")) && listed.contains(&skill("builder")),
        "{listed:?}"
    );
    assert_eq!(diff_paths(&p, &ws), empty());
}

#[test]
fn a_skill_without_the_marker_is_never_written() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let path = ws.join(".agents/skills/loom-builder/SKILL.md");
    write(&path, "detached by the consumer\n");
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
    // Not UTF-8 is not "absent".
    fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
}

#[test]
fn a_payload_whose_skills_cannot_be_generated_removes_none() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    // A role with no description: generation fails as a whole.
    write(&defaults.join("roles/broken.md"), "no heading\n");
    write(&defaults.join(".claude/commands/loom/broken.md"), "no heading\n");
    let (_, _, removed) = diff_paths(&payload(&defaults), &ws);
    assert!(removed.iter().all(|p| !p.starts_with(".agents/")), "{removed:?}");
}

/// Ownership is the marker's position, not its presence (#17962): a page or
/// a `SKILL.md` that merely quotes the marker -- in a fence, mid-line, as an
/// indented line, bare on line 1, or after an unclosed `---` -- is the
/// consumer's and is never removed, beside a shipped skill or under a `loom-`
/// name the payload never generated. A genuine retired file still goes, CRLF
/// included.
#[test]
fn a_file_that_only_quotes_the_marker_is_never_removed() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let marker = crate::agent_skills::MARKER;
    let page = |n: &str| format!(".agents/skills/loom-builder/references/{n}.md");
    let kept = [
        (page("fenced"), format!("# Notes\n\n```\n{marker}\n```\n")),
        (page("midline"), format!("see {marker} in SKILL.md\n")),
        (page("indented"), format!("  {marker}\n")),
        // Named like an entry point, but a page: it needs line 1.
        (page("SKILL"), format!("---\nname: mine\n---\n{marker}\n")),
        // Even a proven page of that name: no landing path vouches for it.
        (".agents/skills/loom-builder/sub/SKILL.md".to_string(), format!("{marker}\n")),
        (
            ".agents/skills/loom-builder/NOTES.md".to_string(),
            format!("{marker}: ours, mid-line\n"),
        ),
        (
            ".agents/skills/loom-custom/SKILL.md".to_string(),
            format!("---\nname: loom-custom\n---\n# Mine\n\n```\n{marker}\n```\n"),
        ),
        (
            ".agents/skills/loom-bare/SKILL.md".to_string(),
            format!("{marker}\nmy own skill\n"),
        ),
        (
            ".agents/skills/loom-unclosed/SKILL.md".to_string(),
            format!("---\n{marker}\nmy own skill\n"),
        ),
    ];
    for (rel, text) in &kept {
        write(&ws.join(rel), text);
    }
    // Genuine generated files, checked out Windows-style: still Loom's.
    let crlf_page = page("crlf");
    write(&ws.join(&crlf_page), &format!("{marker}\r\ngone page\r\n"));
    let gone = ".agents/skills/loom-gone/SKILL.md";
    write(&ws.join(gone), &format!("---\r\nname: loom-gone\r\n---\r\n{marker}\r\nold\r\n"));

    let p = payload(&defaults);
    let mut removed = diff_paths(&p, &ws).2;
    removed.sort();
    let mut expected = strings(&[&crlf_page, gone]);
    expected.sort();
    assert_eq!(removed, expected);

    resync_workspace_with(&p, &ws).unwrap();
    assert!(!ws.join(&crlf_page).exists());
    assert!(!ws.join(".agents/skills/loom-gone").exists());
    for (rel, text) in &kept {
        assert_eq!(&read(&ws.join(rel)), text, "{rel} must be byte-identical");
    }
    assert_eq!(diff_paths(&p, &ws), empty());
}

/// Every file the generator writes from the real `defaults/` is proven
/// generated by position (#17962): the predicate and the generator agree, so
/// a resync never keeps a genuine stale file for want of the shape.
#[test]
fn every_file_the_generator_writes_proves_generated() {
    let embedded = Payload::embedded().unwrap();
    let defaults = embedded.defaults();
    let generated = crate::agent_skills::generate_all(defaults).unwrap();
    let pages = generated
        .iter()
        .filter(|s| s.name.contains("/references/"))
        .count();
    assert!(generated.len() > 20 && pages > 10, "{:?} files, {pages} pages", generated.len());
    for skill in &generated {
        assert!(
            crate::agent_skills::is_generated(
                &skill.content,
                crate::agent_skills::MarkerSite::of(
                    &defaults.join(".agents/skills"),
                    &skill.out_path
                )
            ),
            "{}",
            skill.out_path.display()
        );
    }
}

/// A `references/` page of a sub-document that left the command tree retires
/// on its own while its skill stays (#17871), by the proofs that retire a
/// whole skill: the marker in the installed file and nothing generated at
/// that path. The page without the marker, a pinned one and a symlink are the
/// consumer's; the skill's own `SKILL.md` is untouched.
#[cfg(unix)]
#[test]
fn a_retired_reference_page_is_removed_while_its_skill_stays() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    write(
        &defaults.join(".claude/commands/loom/builder-pr.md"),
        "---\ndisable-model-invocation: true\n---\n# Builder PR\n",
    );
    let ws = current_workspace(tmp.path(), &defaults);
    let skill = |n: &str| format!(".agents/skills/loom-{n}/SKILL.md");
    let page = |n: &str| format!(".agents/skills/loom-builder/references/{n}.md");
    let marker = crate::agent_skills::MARKER;
    write(
        &ws.join(page("old-notes")),
        &format!("{marker}\n<!-- GENERATED FILE -->\nold notes\n"),
    );
    write(&ws.join(page("mine")), "my own notes\n");
    write(&ws.join(page("pinned")), &format!("{marker}\npinned\n"));
    write(
        &ws.join(".loom/resync-ignore"),
        "agents-skills/loom-builder/references/pinned.md\n",
    );
    let elsewhere = tmp.path().join("elsewhere.md");
    write(&elsewhere, "outside\n");
    std::os::unix::fs::symlink(&elsewhere, ws.join(page("linked"))).unwrap();
    write(&ws.join(".agents/skills/loom-builder/NOTES.md"), "mine too\n");

    let p = payload(&defaults);
    let (added, _, removed) = diff_paths(&p, &ws);
    assert!(added.contains(&page("builder-pr")), "{added:?}");
    assert_eq!(removed, vec![page("old-notes")]);

    resync_workspace_with(&p, &ws).unwrap();
    assert!(!ws.join(page("old-notes")).exists());
    assert_eq!(
        read(&ws.join(page("builder-pr"))),
        generated_skill(&defaults, "builder/references/builder-pr")
    );
    assert_eq!(read(&ws.join(page("mine"))), "my own notes\n");
    assert_eq!(read(&ws.join(page("pinned"))), format!("{marker}\npinned\n"));
    assert!(ws.join(page("linked")).is_symlink());
    assert_eq!(read(&elsewhere), "outside\n");
    assert_eq!(read(&ws.join(".agents/skills/loom-builder/NOTES.md")), "mine too\n");
    assert_eq!(read(&ws.join(skill("builder"))), generated_skill(&defaults, "builder"));
    assert_eq!(diff_paths(&p, &ws), empty());
}

/// The shape #17871 leaves in an installed repo: the command file the retired
/// list names, the page generated from it, and a manifest entry for each.
/// One resync removes both files and drops both entries.
#[test]
fn a_retired_command_and_its_generated_page_leave_together() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let command = ".claude/commands/loom/old-notes.md";
    let page = ".agents/skills/loom-builder/references/old-notes.md";
    write(&ws.join(command), "---\ndisable-model-invocation: true\n---\n# Old notes\n");
    write(
        &ws.join(page),
        &format!("{}\n<!-- GENERATED FILE -->\nold notes\n", crate::agent_skills::MARKER),
    );
    write(
        &defaults.join(RETIRED_LIST),
        &format!("commands/loom/old-notes.md\n{}", read(&defaults.join(RETIRED_LIST))),
    );
    write(
        &ws.join(META),
        &format!(
            "{{\n  \"loom_version\": \"0.19.900\",\n  \"installed_files\": [\"{command}\", \"{page}\"]\n}}\n"
        ),
    );

    let p = payload(&defaults);
    let (added, changed, removed) = diff_paths(&p, &ws);
    assert!(added.is_empty() && changed.is_empty(), "{added:?} {changed:?}");
    let mut removed = removed;
    removed.sort();
    let mut expected = strings(&[command, page]);
    expected.sort();
    assert_eq!(removed, expected);

    resync_workspace_with(&p, &ws).unwrap();
    assert!(!ws.join(command).exists());
    assert!(!ws.join(page).exists());
    assert!(ws.join(".agents/skills/loom-builder/SKILL.md").exists());
    assert!(installed_files(&ws).is_empty(), "{:?}", installed_files(&ws));
    assert_eq!(diff_paths(&p, &ws), empty());
}

/// No generated skill set, no authority to retire a page either.
#[test]
fn a_payload_whose_skills_cannot_be_generated_removes_no_page() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    write(
        &defaults.join(".claude/commands/loom/builder-pr.md"),
        "---\ndisable-model-invocation: true\n---\n# Builder PR\n",
    );
    let ws = current_workspace(tmp.path(), &defaults);
    let page = ws.join(".agents/skills/loom-builder/references/old-notes.md");
    write(&page, &format!("{}\nold notes\n", crate::agent_skills::MARKER));
    write(&defaults.join("roles/broken.md"), "no heading\n");
    write(&defaults.join(".claude/commands/loom/broken.md"), "no heading\n");
    let (_, _, removed) = diff_paths(&payload(&defaults), &ws);
    assert!(removed.iter().all(|p| !p.starts_with(".agents/")), "{removed:?}");
    resync_workspace_with(&payload(&defaults), &ws).unwrap();
    assert!(page.exists());
}

/// The real payload never retires a page it generates (#17871): a resync
/// into an empty workspace writes every file the generator produces from the
/// real `defaults/`, and removes nothing under `.agents/skills/`.
#[test]
fn the_real_payload_adds_every_generated_page_and_removes_no_skill_file() {
    let embedded = Payload::embedded().unwrap();
    let defaults = embedded.defaults();
    let generated = crate::agent_skills::generate_all(defaults).unwrap();
    assert!(
        generated.iter().any(|s| s.name.contains("/references/")),
        "the fixture needs at least one generated page"
    );
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(
        &ws.join(META),
        "{\n  \"loom_version\": \"0.19.900\",\n  \"installed_files\": []\n}\n",
    );
    let diff = materialize_with(&embedded, &ws).unwrap();
    assert!(
        diff.removed
            .iter()
            .all(|p| !p.starts_with(".agents/skills/")),
        "{:?}",
        diff.removed
    );
    let missing: Vec<String> = generated
        .iter()
        .filter_map(|s| s.out_path.strip_prefix(defaults).ok())
        .map(|rel| rel.to_string_lossy().into_owned())
        .filter(|rel| !diff.added.contains(rel))
        .collect();
    assert!(missing.is_empty(), "generated files the resync did not add: {missing:?}");
}

#[test]
fn a_reference_only_payload_leaves_installed_skills_alone() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let skill_paths: Vec<_> = ["builder", "judge"]
        .map(|role| {
            let path = ws.join(format!(".agents/skills/loom-{role}/SKILL.md"));
            let content = read(&path);
            assert!(content.contains(crate::agent_skills::MARKER));
            for relative in [
                format!("roles/{role}.md"),
                format!(".claude/commands/loom/{role}.md"),
            ] {
                fs::remove_file(defaults.join(relative)).unwrap();
            }
            (path, content)
        })
        .into();
    write(
        &defaults.join(".claude/commands/loom/builder-pr.md"),
        "---\ndisable-model-invocation: true\n---\n# Builder PR\n",
    );

    let (added, changed, removed) = diff_paths(&payload(&defaults), &ws);
    for paths in [added, changed, removed] {
        assert!(paths.iter().all(|p| !p.starts_with(".agents/")), "{paths:?}");
    }
    resync_workspace_with(&payload(&defaults), &ws).unwrap();
    for (path, content) in skill_paths {
        assert_eq!(read(&path), content);
    }
}

#[test]
fn an_oversized_skill_aborts_resync_without_touching_the_workspace() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    write(
        &defaults.join(".claude/commands/loom/judge.md"),
        &format!(
            "# Judge\n\nDescription.\n\n{}\n",
            "x".repeat(crate::agent_skills::MAX_SKILL_BYTES)
        ),
    );
    let before = freeze(&ws);
    let error = resync_workspace_with(&payload(&defaults), &ws).unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("loom-judge/SKILL.md exceeds size limit"), "{error}");
    assert_eq!(before, snapshot(&ws));
}

#[test]
fn single_file_docs_update_when_present_and_biome_backfills() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    write(&ws.join(".claude/README.md"), "claude readme v1\n");
    fs::remove_file(ws.join(".github/CONFIGURATION.md")).unwrap();
    fs::remove_file(ws.join(".claude/biome.jsonc")).unwrap();

    let (added, changed, removed) = diff_paths(&payload(&defaults), &ws);
    assert_eq!(added, strings(&[".claude/biome.jsonc"]));
    assert_eq!(changed, strings(&[".claude/README.md"]));
    assert!(removed.is_empty());
    resync_workspace_with(&payload(&defaults), &ws).unwrap();
    assert!(!ws.join(".github/CONFIGURATION.md").exists(), "never created");
    assert_eq!(read(&ws.join(".claude/README.md")), "claude readme v2\n");
}

/// #17242: the retired bash engine goes with the dispatcher that ran it, and
/// stays when the repo pins that dispatcher.
#[test]
fn the_retired_bash_engine_stays_while_a_pinned_dispatcher_runs_it() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    write(
        &defaults.join("hooks/guard-destructive.sh"),
        "#!/bin/sh\nloom-daemon guard bash\n",
    );
    write(&defaults.join(".loom-retired.list"), "hooks/guard-destructive-generic.sh\n");
    let ws = current_workspace(tmp.path(), &defaults);
    let engine = ".loom/hooks/guard-destructive-generic.sh";
    write(&ws.join(engine), "#!/bin/sh\n");
    write(
        &ws.join(".loom/hooks/guard-destructive.sh"),
        "#!/bin/sh\nexec \"${0%/*}/guard-destructive-generic.sh\"\n",
    );

    let (_, _, removed) = diff_paths(&payload(&defaults), &ws);
    assert_eq!(removed, strings(&[engine]));

    write(&ws.join(".loom/resync-ignore"), "hooks/guard-destructive.sh\n");
    let (_, _, removed) = diff_paths(&payload(&defaults), &ws);
    assert!(removed.is_empty(), "{removed:?}");
}

#[cfg(unix)]
#[test]
fn retired_sweep_removes_unrecorded_files_and_respects_pins_and_symlinks() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    write(&ws.join(".loom/scripts/old.sh"), "retired, never recorded\n");
    write(&ws.join(".loom/scripts/pinned.sh"), "kept by pin\n");
    write(&ws.join(".claude/commands/loom/old.md"), "kept by the script's pin form\n");
    write(&ws.join(".loom/resync-ignore"), "scripts/pinned.sh\ncommands/loom/old.md\n");
    let elsewhere = tmp.path().join("elsewhere.sh");
    write(&elsewhere, "outside\n");
    std::os::unix::fs::symlink(&elsewhere, ws.join(".loom/scripts/linked.sh")).unwrap();
    write(&ws.join(".loom/scripts/stray.sh"), "unlisted, repo's\n");
    write(&tmp.path().join("escape.sh"), "outside the repo\n");

    let (added, changed, removed) = diff_paths(&payload(&defaults), &ws);
    assert!(added.is_empty() && changed.is_empty(), "{added:?} {changed:?}");
    assert_eq!(removed, strings(&[".loom/scripts/old.sh"]));
    resync_workspace_with(&payload(&defaults), &ws).unwrap();
    assert!(!ws.join(".loom/scripts/old.sh").exists());
    assert!(ws.join(".loom/scripts/pinned.sh").exists());
    assert!(ws.join(".claude/commands/loom/old.md").exists());
    assert!(ws.join(".loom/scripts/linked.sh").is_symlink());
    assert_eq!(read(&elsewhere), "outside\n");
    assert!(ws.join(".loom/scripts/stray.sh").exists());
    assert!(tmp.path().join("escape.sh").exists());
}

/// Every `installed_files` entry names a file in the workspace. The list is
/// deletion evidence (#14012), so an entry with nothing behind it is the
/// phantom #16132 reports.
fn assert_every_recorded_file_exists(ws: &Path) {
    let missing: Vec<String> = installed_files(ws)
        .into_iter()
        .filter(|p| !ws.join(p).is_file())
        .collect();
    assert!(missing.is_empty(), "installed_files names nothing on disk: {missing:?}");
}

/// #16132, measured at `origin/main` before any code change. The reported
/// shape is an `installed_files` entry with no file behind it, for a path on
/// `.loom-retired.list`. A retired entry can only reach `installed_files`
/// through `diff.added`, so the payload must ship it, and `apply` writes every
/// path it records. So the file is installed like any other the payload ships
/// (`sweep_retired` leaves a shipped path alone: a list that still names an
/// un-retired file must not delete it on every resync) and the entry has its
/// file. The daemon's extension produces no phantom.
#[test]
fn a_retired_entry_the_payload_also_ships_is_written_and_recorded_together() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    write(&defaults.join("scripts/leftover.sh"), "#!/bin/sh\nleftover\n");
    write(
        &defaults.join(RETIRED_LIST),
        &format!("scripts/leftover.sh\n{}", read(&defaults.join(RETIRED_LIST))),
    );
    assert!(!ws.join(".loom/scripts/leftover.sh").exists());

    let p = payload(&defaults);
    let (added, changed, removed) = diff_paths(&p, &ws);
    assert_eq!(added, strings(&[".loom/scripts/leftover.sh"]));
    assert!(changed.is_empty() && removed.is_empty(), "{changed:?} {removed:?}");

    let outcome = resync_workspace_with(&p, &ws).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    assert_eq!(read(&ws.join(".loom/scripts/leftover.sh")), "#!/bin/sh\nleftover\n");
    assert_eq!(installed_files(&ws), strings(&[".loom/scripts/leftover.sh"]));
    assert_every_recorded_file_exists(&ws);
    assert_eq!(diff_paths(&p, &ws), empty());
}

/// The shape the consumer repos were actually in (#16132): an earlier release
/// shipped a file and recorded it, a later one lists it as retired and no
/// longer ships it. The daemon's resync removes the file AND drops the entry,
/// so prune and extend agree on the path. (The stale entries the issue saw
/// were left by `resync-installed.sh` runs before #14012, which deleted the
/// file and kept the entry.)
#[test]
fn a_recorded_retired_file_is_removed_and_its_entry_dropped() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    write(&ws.join(".loom/scripts/old.sh"), "retired, recorded by an earlier release\n");
    write(
        &ws.join(META),
        "{\n  \"loom_version\": \"0.19.900\",\n  \"installed_files\": [\".loom/scripts/a.sh\", \
         \".loom/scripts/old.sh\"]\n}\n",
    );
    assert_every_recorded_file_exists(&ws);

    let p = payload(&defaults);
    let (added, changed, removed) = diff_paths(&p, &ws);
    assert!(added.is_empty() && changed.is_empty(), "{added:?} {changed:?}");
    assert_eq!(removed, strings(&[".loom/scripts/old.sh"]));

    let outcome = resync_workspace_with(&p, &ws).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    assert!(!ws.join(".loom/scripts/old.sh").exists());
    assert_eq!(installed_files(&ws), strings(&[".loom/scripts/a.sh"]));
    assert_every_recorded_file_exists(&ws);
    assert_eq!(diff_paths(&p, &ws), empty());
}

/// No release ships a path its own retired list names, so the `shipped` guard
/// in `sweep_retired` is never what keeps a retired file out of a consumer:
/// the file is simply not in the payload. If this fails, the payload would
/// install a retired path and record it (the first case above).
#[test]
fn the_real_payload_ships_no_retired_path() {
    let embedded = Payload::embedded().unwrap();
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(
        &ws.join(META),
        "{\n  \"loom_version\": \"0.19.900\",\n  \"installed_files\": []\n}\n",
    );
    let diff = materialize_with(&embedded, &ws).unwrap();
    let list = read(&embedded.defaults().join(RETIRED_LIST));
    let retired: BTreeSet<String> = retired_entries(&list).filter_map(retired_target).collect();
    assert!(!retired.is_empty());
    let shipped_retired: Vec<&String> =
        diff.added.iter().filter(|p| retired.contains(*p)).collect();
    assert!(shipped_retired.is_empty(), "{shipped_retired:?}");
}

#[test]
fn gitignore_block_is_merged_never_recorded_and_never_created() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let current = read(&ws.join(".gitignore"));
    let begin = current.find("# >>> loom-managed").unwrap();
    let end = current.find("# <<< loom-managed").unwrap();
    let stale = format!(
        "node_modules/\n{}.loom/only-old-pattern\n{}\n# after\ndist/\n",
        &current[begin..end],
        current[end..].trim_end()
    );
    write(&ws.join(".gitignore"), &stale);

    let (added, changed, removed) = diff_paths(&payload(&defaults), &ws);
    assert_eq!((added, changed, removed), (vec![], strings(&[".gitignore"]), vec![]));
    resync_workspace_with(&payload(&defaults), &ws).unwrap();
    let merged = read(&ws.join(".gitignore"));
    assert!(merged.starts_with("node_modules/\n# >>> loom-managed"), "{merged}");
    assert!(merged.ends_with("\n# after\ndist/\n"), "{merged}");
    assert!(!merged.contains("only-old-pattern"));
    assert!(!installed_files(&ws).contains(&".gitignore".to_string()));
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());

    fs::remove_file(ws.join(".gitignore")).unwrap();
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
}

/// Make two surfaces stale, so a test can see the rest of the payload
/// resync past a surface that is skipped. Returns their paths, sorted.
fn two_stale_surfaces(ws: &Path, defaults: &Path) -> Vec<String> {
    let judge = ".agents/skills/loom-judge/SKILL.md";
    write(
        &ws.join(judge),
        &generated_skill(defaults, "judge").replace("The judge role.", "old"),
    );
    write(&ws.join(".claude/README.md"), "claude readme v1\n");
    strings(&[judge, ".claude/README.md"])
}

fn skipped_paths(p: &Payload, ws: &Path) -> Vec<(String, bool)> {
    materialize_with(p, ws)
        .unwrap()
        .skipped_surfaces
        .into_iter()
        .map(|s| (s.path, matches!(s.why, SkipReason::Unusable(_))))
        .collect()
}

#[test]
fn a_gitignore_that_is_not_utf8_is_skipped_and_the_rest_resyncs() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let odd: &[u8] = b"node_modules/\n\xff\xfe latin\xe9\n# >>> loom-managed\n.loom/old\n";
    fs::write(ws.join(".gitignore"), odd).unwrap();
    let stale = two_stale_surfaces(&ws, &defaults);

    let p = payload(&defaults);
    // The file is not in the diff in any role: not written, not removed.
    assert_eq!(diff_paths(&p, &ws), (vec![], stale, vec![]));
    assert_eq!(skipped_paths(&p, &ws), vec![(".gitignore".to_string(), true)]);

    let outcome = resync_workspace_with(&p, &ws).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    assert_eq!(fs::read(ws.join(".gitignore")).unwrap(), odd);
    assert_eq!(read(&ws.join(".claude/README.md")), "claude readme v2\n");
    assert_eq!(
        read(&ws.join(".agents/skills/loom-judge/SKILL.md")),
        generated_skill(&defaults, "judge")
    );
    assert!(!installed_files(&ws).contains(&".gitignore".to_string()));
    assert_eq!(diff_paths(&p, &ws), empty());
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(fs::read(ws.join(".gitignore")).unwrap(), odd);
}

#[test]
fn a_directory_at_a_skill_path_is_skipped_and_the_rest_resyncs() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let skill = ".agents/skills/loom-builder/SKILL.md";
    fs::remove_file(ws.join(skill)).unwrap();
    let inside = ws.join(skill).join("notes.txt");
    let kept = format!("{}\nthe repo's own\n", crate::agent_skills::MARKER);
    write(&inside, &kept);
    let stale = two_stale_surfaces(&ws, &defaults);

    let p = payload(&defaults);
    assert_eq!(diff_paths(&p, &ws), (vec![], stale, vec![]));
    assert_eq!(skipped_paths(&p, &ws), vec![(skill.to_string(), true)]);

    let outcome = resync_workspace_with(&p, &ws).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    assert!(ws.join(skill).is_dir(), "still the repo's directory");
    assert_eq!(read(&inside), kept);
    assert_eq!(read(&ws.join(".claude/README.md")), "claude readme v2\n");
    assert_eq!(
        read(&ws.join(".agents/skills/loom-judge/SKILL.md")),
        generated_skill(&defaults, "judge")
    );
    assert!(!installed_files(&ws).contains(&skill.to_string()));
    assert_eq!(diff_paths(&p, &ws), empty());
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
}

#[test]
fn other_odd_destinations_are_skipped_too() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    // A regular file where a skill's directory should be, and a directory
    // where a backfilled single file should be.
    fs::remove_dir_all(ws.join(".agents/skills/loom-builder")).unwrap();
    write(&ws.join(".agents/skills/loom-builder"), "a file, not a directory\n");
    fs::remove_file(ws.join(".claude/biome.jsonc")).unwrap();
    write(&ws.join(".claude/biome.jsonc/inner.json"), "{}\n");
    let before = freeze(&ws);

    let p = payload(&defaults);
    assert_eq!(diff_paths(&p, &ws), empty());
    assert_eq!(
        skipped_paths(&p, &ws),
        vec![
            (".agents/skills/loom-builder/SKILL.md".to_string(), true),
            (".claude/biome.jsonc".to_string(), true),
        ]
    );
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(before, snapshot(&ws));
}

/// An install made before #16398 still carries a date line and root-relative
/// links in its guides. The resync brings both up to the template: no skip,
/// no error, and the file ends as the template byte for byte.
#[test]
fn guides_installed_with_a_date_line_converge_to_the_template() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let dated = |name: &str| {
        format!(
            "# {name} guide rev 1\n\n**Installation Date**: 2025-05-05\n\n\
             See [docs](.loom/docs/x.md).\n\nLast updated: 2025-05-05\n"
        )
    };
    write(&ws.join(".loom/CLAUDE.md"), &dated("claude"));
    write(&ws.join(".loom/AGENTS.md"), &dated("agents"));

    let p = payload(&defaults);
    assert_eq!(skipped_paths(&p, &ws), vec![]);
    let (added, changed, removed) = diff_paths(&p, &ws);
    assert!(added.is_empty() && removed.is_empty(), "{added:?} {removed:?}");
    assert_eq!(changed, strings(&[".loom/AGENTS.md", ".loom/CLAUDE.md"]));
    let outcome = resync_workspace_with(&p, &ws).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    assert_eq!(read(&ws.join(".loom/CLAUDE.md")), guide_template("claude", 1));
    assert_eq!(read(&ws.join(".loom/AGENTS.md")), guide_template("agents", 1));
    for name in ["CLAUDE.md", "AGENTS.md"] {
        let text = read(&ws.join(".loom").join(name));
        assert!(!text.contains("2025-05-05"), "{name}: {text}");
        assert!(!text.contains("](.loom/"), "{name}: {text}");
    }
    assert_eq!(diff_paths(&p, &ws), empty());
}

/// The edge the issue names: a repo that pins a guide in
/// `.loom/resync-ignore` keeps it, date line and all. The pin is read before
/// any guide is staged, so a pinned guide is never in the diff, never
/// written, and never reported as skipped.
#[test]
fn a_pinned_guide_is_left_alone_date_line_and_all() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let dated = "# claude guide rev 1\n\n**Installation Date**: 2025-05-05\n\n\
                 See [docs](.loom/docs/x.md).\n\nLast updated: 2025-05-05\n";
    write(&ws.join(".loom/CLAUDE.md"), dated);
    write(&ws.join(".loom/AGENTS.md"), dated);
    write(&ws.join(".loom/resync-ignore"), ".loom/CLAUDE.md\n");
    write(&defaults.join(".loom/CLAUDE.md"), &guide_template("claude", 2));
    write(&defaults.join(".loom/AGENTS.md"), &guide_template("agents", 2));

    let p = payload(&defaults);
    let (added, changed, removed) = diff_paths(&p, &ws);
    assert!(added.is_empty() && removed.is_empty(), "{added:?} {removed:?}");
    assert_eq!(changed, strings(&[".loom/AGENTS.md"]), "the pinned guide is not in the diff");
    assert_eq!(skipped_paths(&p, &ws), vec![]);
    resync_workspace_with(&p, &ws).unwrap();
    assert_eq!(read(&ws.join(".loom/CLAUDE.md")), dated, "pinned: byte for byte as it was");
    assert_eq!(read(&ws.join(".loom/AGENTS.md")), guide_template("agents", 2));
    assert_eq!(diff_paths(&p, &ws), empty());
}

#[test]
fn guides_change_only_with_the_template() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    // Same template: nothing to do.
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());

    // A changed template: both guides written as it renders.
    write(&defaults.join(".loom/CLAUDE.md"), &guide_template("claude", 2));
    write(&defaults.join(".loom/AGENTS.md"), &guide_template("agents", 2));
    let (_, changed, _) = diff_paths(&payload(&defaults), &ws);
    assert_eq!(changed, strings(&[".loom/AGENTS.md", ".loom/CLAUDE.md"]));
    resync_workspace_with(&payload(&defaults), &ws).unwrap();
    assert_eq!(read(&ws.join(".loom/CLAUDE.md")), guide_template("claude", 2));
    assert_eq!(read(&ws.join(".loom/AGENTS.md")), guide_template("agents", 2));
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
}

#[test]
fn guides_are_never_created() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    fs::remove_file(ws.join(".loom/AGENTS.md")).unwrap();
    write(&defaults.join(".loom/CLAUDE.md"), &guide_template("claude", 2));
    write(&defaults.join(".loom/AGENTS.md"), &guide_template("agents", 2));
    let (added, changed, _) = diff_paths(&payload(&defaults), &ws);
    assert!(added.is_empty(), "{added:?}");
    assert_eq!(changed, strings(&[".loom/CLAUDE.md"]));
    assert!(!ws.join(".loom/AGENTS.md").exists());
}

#[test]
fn a_template_needing_a_value_only_the_installer_has_leaves_the_guide_alone() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    // Before #16398 the install date was the one placeholder a resync could
    // read back from the installed file. Nothing reads it any more, so it is
    // blocked like every other value only the installer has.
    for placeholder in ["{{LOOM_VERSION}}", "{{INSTALL_DATE}}", "{{REPO_OWNER}}"] {
        write(
            &defaults.join(".loom/CLAUDE.md"),
            &format!("{}\n{placeholder}\n", guide_template("claude", 2)),
        );
        assert_eq!(diff_paths(&payload(&defaults), &ws), empty(), "{placeholder}");
        assert_eq!(
            read(&ws.join(".loom/CLAUDE.md")),
            guide_template("claude", 1),
            "{placeholder}: the guide must be left as it is"
        );
    }
    // Lower-case or unclosed braces are prose, not a placeholder.
    write(
        &defaults.join(".loom/CLAUDE.md"),
        &format!("{}\n{{{{workspace}}}} {{{{ \n", guide_template("claude", 2)),
    );
    let (_, changed, _) = diff_paths(&payload(&defaults), &ws);
    assert_eq!(changed, strings(&[".loom/CLAUDE.md"]));
}

#[test]
fn each_skip_is_logged_once_per_repo() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    // A directory where a single-file surface should be: unusable, skipped.
    fs::remove_file(ws.join(".claude/README.md")).unwrap();
    write(&ws.join(".claude/README.md/inner.txt"), "the repo's own directory\n");
    let p = payload(&defaults);
    assert_eq!(skipped_paths(&p, &ws), vec![(".claude/README.md".to_string(), true)]);

    // Once per repo and path for the life of the process, however many
    // ticks (or default-branch commits) stage it again.
    let (repo_a, repo_b) = (tmp.path().join("a"), tmp.path().join("b"));
    let readme = ".claude/README.md";
    assert!(first_report(&repo_a, readme));
    assert!(!first_report(&repo_a, readme));
    assert!(first_report(&repo_a, ".claude/biome.jsonc"));
    assert!(first_report(&repo_b, readme));
    let skipped = materialize_with(&p, &ws).unwrap().skipped_surfaces;
    log_skipped_once(&repo_a, &skipped);
    assert!(!first_report(&repo_a, readme));
}

#[test]
fn a_full_resync_touches_no_repo_owned_file_and_a_second_one_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let repo_owned = [
        ".loom/config.json",
        "package.json",
        "CLAUDE.md",
        ".gitattributes",
    ];
    let kept: Vec<String> = repo_owned.iter().map(|p| read(&ws.join(p))).collect();
    // Every covered surface stale at once.
    write(&ws.join(".agents/skills/loom-builder/SKILL.md"), crate::agent_skills::MARKER);
    write(&ws.join(".claude/README.md"), "old\n");
    write(&ws.join(".github/CONFIGURATION.md"), "old\n");
    fs::remove_file(ws.join(".claude/biome.jsonc")).unwrap();
    write(&ws.join(".gitignore"), "mine/\n");
    write(&ws.join(".loom/scripts/old.sh"), "retired\n");
    write(&defaults.join(".loom/CLAUDE.md"), &guide_template("claude", 3));
    write(&defaults.join(".loom/AGENTS.md"), &guide_template("agents", 3));

    let outcome = resync_workspace_with(&payload(&defaults), &ws).unwrap();
    let ResyncOutcome::Applied { written } = outcome else {
        panic!("{outcome:?}");
    };
    for p in [
        ".agents/skills/loom-builder/SKILL.md",
        ".claude/README.md",
        ".github/CONFIGURATION.md",
        ".claude/biome.jsonc",
        ".gitignore",
        ".loom/scripts/old.sh",
        ".loom/CLAUDE.md",
        ".loom/AGENTS.md",
    ] {
        assert!(written.contains(&p.to_string()), "{p} not in {written:?}");
    }
    for (p, before) in repo_owned.iter().zip(&kept) {
        assert_eq!(&read(&ws.join(p)), before, "{p} must be byte-identical");
    }

    let before = freeze(&ws);
    assert_eq!(
        resync_workspace_with(&payload(&defaults), &ws).unwrap(),
        ResyncOutcome::Unchanged
    );
    assert_eq!(before, snapshot(&ws), "a second resync writes nothing, metadata included");
}

#[cfg(unix)]
#[test]
fn a_symlinked_parent_of_an_extra_surface_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    let outside = tmp.path().join("shared-agents");
    fs::rename(ws.join(".agents"), &outside).unwrap();
    fs::remove_file(outside.join("skills/loom-judge/SKILL.md")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join(".agents")).unwrap();
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
    assert!(!outside.join("skills/loom-judge/SKILL.md").exists());
}

#[test]
fn pins_hold_in_the_scripts_report_form() {
    assert_eq!(
        pin_names(".agents/skills/loom-x/SKILL.md"),
        strings(&[
            ".agents/skills/loom-x/SKILL.md",
            "agents-skills/loom-x/SKILL.md"
        ])
    );
    assert_eq!(
        pin_names(".claude/commands/loom/x.md"),
        strings(&[".claude/commands/loom/x.md", "commands/loom/x.md"])
    );
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);
    write(&ws.join(".agents/skills/loom-builder/SKILL.md"), crate::agent_skills::MARKER);
    write(&ws.join(".loom/resync-ignore"), "agents-skills/loom-builder/SKILL.md\n");
    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
}

/// The shipped templates hold nothing a resync could not reproduce (#16398):
/// no placeholder at all, no install-date line, and link targets already in
/// their installed form. A placeholder would make every resync of every repo
/// stop refreshing that guide, and a root-relative link would be installed
/// unrewritten since nothing rewrites it any more; fail here instead, so
/// either change is made deliberately.
#[test]
fn the_real_guide_templates_hold_no_placeholder_and_no_root_relative_link() {
    for name in ["CLAUDE.md", "AGENTS.md"] {
        let template = read(&real_defaults().join(".loom").join(name));
        assert_eq!(unreproducible_placeholders(&template), Vec::<String>::new(), "{name}");
        assert!(!template.contains("{{INSTALL_DATE}}"), "{name}");
        assert!(!template.contains("**Installation Date**"), "{name}");
        assert!(!template.contains("Last updated:"), "{name}");
        assert!(!template.contains("](.loom/"), "{name}: root-relative link target");
        assert!(!template.contains("](.github/"), "{name}: root-relative link target");
    }
    assert_eq!(
        unreproducible_placeholders("{{A_B}} {{INSTALL_DATE}} {{x}} {{A_B}} {{"),
        vec!["{{A_B}}", "{{INSTALL_DATE}}"]
    );
}

/// #16398: the installed guide is the template. `init` renders it with the
/// repo's owner and name, the release's version and commit and today's date;
/// the resync with none of those. Both must give the template's own bytes,
/// so the file is the same in every install of a release and an unchanged
/// release is an empty diff.
#[test]
fn the_real_guides_render_to_the_template_on_any_date_and_repo() {
    use super::super::super::templates::LoomMetadata;
    let tmp = TempDir::new().unwrap();
    let defaults = real_defaults();
    let metadata = |date: &str, version: &str| LoomMetadata {
        version: Some(version.to_string()),
        commit: Some("c0ffee".to_string()),
        install_date: date.to_string(),
        requires_daemon: None,
    };
    let staged = tmp.path().join("stage");
    for name in ["CLAUDE.md", "AGENTS.md"] {
        let template = read(&defaults.join(".loom").join(name));
        let first = render_dotloom_guide(
            &template,
            Some("one"),
            Some("r"),
            &metadata("2024-12-31", "9.9.9"),
        );
        let second = render_dotloom_guide(&template, None, None, &metadata("1999-01-01", "0.0.1"));
        assert_eq!(first, template, "{name}: init on 2024-12-31");
        assert_eq!(second, template, "{name}: init on 1999-01-01");
        assert_eq!(first, second, "{name}");

        // What the resync writes over a copy of either install.
        let dst = staged.join(".loom").join(name);
        write(&dst, &second);
        assert!(stage_guide(&defaults.join(".loom").join(name), &dst).unwrap());
        assert_eq!(read(&dst), template, "{name}: resync");
    }
}

#[test]
fn retired_targets_map_like_the_script_and_stay_inside_the_export() {
    assert_eq!(retired_target("scripts/a.sh").as_deref(), Some(".loom/scripts/a.sh"));
    assert_eq!(retired_target("bin/loom").as_deref(), Some(".loom/bin/loom"));
    assert_eq!(
        retired_target("commands/loom/x.md").as_deref(),
        Some(".claude/commands/loom/x.md")
    );
    assert_eq!(
        retired_target(".github/CONFIGURATION.md").as_deref(),
        Some(".github/CONFIGURATION.md")
    );
    assert_eq!(retired_target(".loom/README.md").as_deref(), Some(".loom/README.md"));
    for bad in ["other/x", "scripts/../x", "../x", "scripts//x", ""] {
        assert_eq!(retired_target(bad), None, "{bad}");
    }
    let specs = export_pathspecs();
    let list = read(&real_defaults().join(RETIRED_LIST));
    let entries: Vec<&str> = retired_entries(&list).collect();
    assert!(entries.len() >= 10, "{entries:?}");
    for entry in entries {
        let target = retired_target(entry).unwrap_or_else(|| panic!("{entry} maps nowhere"));
        assert!(specs.iter().any(|s| within(&target, s)), "{target} is not exported");
    }
}

#[test]
fn every_extra_surface_is_exported_and_none_is_install_time_only() {
    let specs = export_pathspecs();
    for surface in EXTRA_SURFACES {
        assert!(specs.iter().any(|s| within(surface.path, s)), "{}", surface.path);
        assert!(
            INSTALL_TIME_ONLY.iter().all(|(p, _)| *p != surface.path),
            "{} is both covered and install-time only",
            surface.path
        );
    }
    assert_eq!(specs[..2], [".loom", ".claude/commands/loom"]);
    assert!(!specs.contains(&".loom/CLAUDE.md"), "already inside .loom");
}

/// #13793: `.claude/settings.json` gets the missing Loom hook entries for the
/// staged `.loom/hooks/*`; a second pass changes nothing; a non-JSON file is
/// skipped and reported, byte for byte as it was.
#[test]
fn hook_wiring_surface_wires_idempotently_and_skips_non_json() {
    let defaults = TempDir::new().unwrap();
    let stage = TempDir::new().unwrap();
    let settings = stage.path().join(".claude/settings.json");
    write(&stage.path().join(".loom/hooks/gh-front-env.sh"), "#!/bin/sh\n");
    write(&settings, "{}");

    let (mut shipped, mut skipped) = (BTreeSet::new(), Vec::new());
    stage_extras(defaults.path(), stage.path(), stage.path(), &[], &mut shipped, &mut skipped)
        .unwrap();
    assert!(shipped.contains(".claude/settings.json"), "{shipped:?}");
    let first = read(&settings);
    // #15741: the launcher form resolves the root at run time (`$W`), never
    // embedding `${CLAUDE_PROJECT_DIR}/` as text.
    assert!(first.contains("G=$W/.loom/hooks/gh-front-env.sh"), "{first}");
    assert!(!first.contains("${CLAUDE_PROJECT_DIR}/"), "bare form must not be emitted");
    assert!(!first.contains("skill-router.sh"), "absent script must not be wired");

    let (mut shipped, mut skipped) = (BTreeSet::new(), Vec::new());
    stage_extras(defaults.path(), stage.path(), stage.path(), &[], &mut shipped, &mut skipped)
        .unwrap();
    assert!(!shipped.contains(".claude/settings.json"));
    assert_eq!(read(&settings), first);

    write(&settings, "not json");
    stage_extras(defaults.path(), stage.path(), stage.path(), &[], &mut shipped, &mut skipped)
        .unwrap();
    assert_eq!(read(&settings), "not json");
    assert!(skipped.iter().any(|s| s.path == ".claude/settings.json"));
}

#[test]
fn agents_hooks_absent_creates_canonical_bundle_and_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = current_workspace(tmp.path(), &defaults);

    assert_eq!(diff_paths(&payload(&defaults), &ws), empty());
    assert!(!ws.join(AGENTS_HOOKS_JSON_REL).exists());

    write(&defaults.join("hooks/guard-agy-bridge.sh"), "#!/usr/bin/env bash\n");
    write(&ws.join(".loom/hooks/guard-agy-bridge.sh"), "#!/usr/bin/env bash\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [
            defaults.join("hooks/guard-agy-bridge.sh"),
            ws.join(".loom/hooks/guard-agy-bridge.sh"),
        ] {
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).unwrap();
        }
    }

    let p = payload(&defaults);
    let report = super::super::standalone::run_with(&p, &ws, true).unwrap();
    assert_eq!(report.exit_code(), super::super::standalone::EXIT_DRIFT);
    let rendered = report.render(&ws);
    assert!(rendered.contains("  would add .agents/hooks.json\n"), "{rendered}");
    assert!(!rendered.contains("already in sync"), "{rendered}");
    assert!(!ws.join(AGENTS_HOOKS_JSON_REL).exists());

    assert_eq!(diff_paths(&p, &ws), (strings(&[AGENTS_HOOKS_JSON_REL]), vec![], vec![]));
    let outcome = resync_workspace_with(&p, &ws).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");

    let parsed: serde_json::Value =
        serde_json::from_str(&read(&ws.join(AGENTS_HOOKS_JSON_REL))).unwrap();
    assert_eq!(parsed["loom-guards"], canonical_agy_loom_guards_bundle());
    assert_eq!(
        parsed["loom-guards"]["PreToolUse"][0]["hooks"][0]["command"],
        "../.loom/hooks/guard-agy-bridge.sh"
    );
    assert_eq!(
        parsed["loom-guards"]["Stop"][0]["command"],
        "../.loom/hooks/guard-agy-bridge.sh"
    );
    assert!(!installed_files(&ws).contains(&AGENTS_HOOKS_JSON_REL.to_string()));

    let dry_after = super::super::standalone::run_with(&p, &ws, true).unwrap();
    assert_eq!(dry_after.verdict, super::super::standalone::Verdict::InSync);
    assert_eq!(dry_after.exit_code(), super::super::standalone::EXIT_OK);
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
}

#[test]
fn agents_hooks_merges_sibling_bundle_and_preserves_already_wired_bytes() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    write(&defaults.join("hooks/guard-agy-bridge.sh"), "#!/usr/bin/env bash\n");
    let ws = current_workspace(tmp.path(), &defaults);
    write(
        &ws.join(AGENTS_HOOKS_JSON_REL),
        r#"{
  "repo-skills-handoff": {
    "Stop": [{"type": "command", "command": "./handoff.sh"}]
  },
  "loom-guards": {
    "Stop": [{"type": "command", "command": "./stale.sh"}]
  }
}
"#,
    );

    let p = payload(&defaults);
    let report = super::super::standalone::run_with(&p, &ws, true).unwrap();
    assert_eq!(report.exit_code(), super::super::standalone::EXIT_DRIFT);
    let rendered = report.render(&ws);
    assert!(rendered.contains("  would update .agents/hooks.json\n"), "{rendered}");
    assert!(!rendered.contains("already in sync"), "{rendered}");

    assert_eq!(diff_paths(&p, &ws), (vec![], strings(&[AGENTS_HOOKS_JSON_REL]), vec![]));
    resync_workspace_with(&p, &ws).unwrap();

    let parsed: serde_json::Value =
        serde_json::from_str(&read(&ws.join(AGENTS_HOOKS_JSON_REL))).unwrap();
    assert_eq!(parsed["repo-skills-handoff"]["Stop"][0]["command"], "./handoff.sh");
    assert_eq!(parsed["loom-guards"], canonical_agy_loom_guards_bundle());
    assert!(!installed_files(&ws).contains(&AGENTS_HOOKS_JSON_REL.to_string()));

    let jq_ordered = "{\"repo-skills-handoff\":{\"Stop\":[{\"type\":\"command\",\"command\":\"./handoff.sh\"}]},\"loom-guards\":{\"PreToolUse\":[{\"matcher\":\"*\",\"hooks\":[{\"type\":\"command\",\"command\":\"../.loom/hooks/guard-agy-bridge.sh\"}]}],\"Stop\":[{\"type\":\"command\",\"command\":\"../.loom/hooks/guard-agy-bridge.sh\"}]}}\n";
    write(&ws.join(AGENTS_HOOKS_JSON_REL), jq_ordered);
    assert_eq!(diff_paths(&p, &ws), empty());
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(read(&ws.join(AGENTS_HOOKS_JSON_REL)), jq_ordered);
}

#[test]
fn agents_hooks_skips_invalid_json_non_object_and_pinned() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    write(&defaults.join("hooks/guard-agy-bridge.sh"), "#!/usr/bin/env bash\n");
    let ws = current_workspace(tmp.path(), &defaults);
    let p = payload(&defaults);

    for raw in ["{broken\n", "[]\n"] {
        write(&ws.join(AGENTS_HOOKS_JSON_REL), raw);
        let diff = materialize_with(&p, &ws).unwrap();
        assert!(diff.added.is_empty() && diff.changed.is_empty(), "{diff:?}");
        assert!(
            diff.skipped_surfaces.iter().any(
                |s| s.path == AGENTS_HOOKS_JSON_REL && matches!(s.why, SkipReason::Unusable(_))
            ),
            "{:?}",
            diff.skipped_surfaces
        );
        assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
        assert_eq!(read(&ws.join(AGENTS_HOOKS_JSON_REL)), raw);
    }

    fs::remove_file(ws.join(AGENTS_HOOKS_JSON_REL)).unwrap();
    write(&ws.join(".loom/resync-ignore"), ".agents/hooks.json\n");
    let diff = materialize_with(&p, &ws).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert!(diff.skipped_surfaces.is_empty(), "{:?}", diff.skipped_surfaces);
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert!(!ws.join(AGENTS_HOOKS_JSON_REL).exists());
}

#[cfg(unix)]
#[test]
fn agents_hooks_leaves_symlinked_file_and_dir_untouched() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    write(&defaults.join("hooks/guard-agy-bridge.sh"), "#!/usr/bin/env bash\n");
    let ws = current_workspace(tmp.path(), &defaults);
    let p = payload(&defaults);

    let linked_file = tmp.path().join("external-hooks.json");
    write(&linked_file, "{}\n");
    std::os::unix::fs::symlink(&linked_file, ws.join(AGENTS_HOOKS_JSON_REL)).unwrap();
    assert_eq!(diff_paths(&p, &ws), empty());
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(fs::read_link(ws.join(AGENTS_HOOKS_JSON_REL)).unwrap(), linked_file);
    assert_eq!(read(&linked_file), "{}\n");

    fs::remove_dir_all(ws.join(".agents")).unwrap();
    let outside_dir = tmp.path().join("outside-agents");
    fs::create_dir_all(&outside_dir).unwrap();
    std::os::unix::fs::symlink(&outside_dir, ws.join(".agents")).unwrap();
    let diff = materialize_with(&p, &ws).unwrap();
    assert!(
        !diff.added.iter().any(|a| a.contains("hooks.json"))
            && !diff.changed.iter().any(|c| c.contains("hooks.json")),
        "{diff:?}"
    );
    assert!(!outside_dir.join("hooks.json").exists());

    fs::remove_file(ws.join(".agents")).unwrap();
    let inside_dir = ws.join("vendor-agents");
    fs::create_dir_all(&inside_dir).unwrap();
    std::os::unix::fs::symlink("vendor-agents", ws.join(".agents")).unwrap();
    let diff = materialize_with(&p, &ws).unwrap();
    assert!(
        !diff.added.iter().any(|a| a.contains("hooks.json"))
            && !diff.changed.iter().any(|c| c.contains("hooks.json")),
        "{diff:?}"
    );
    assert!(!inside_dir.join("hooks.json").exists());

    let local = "{ \"sibling\": {} }\n";
    write(&inside_dir.join("hooks.json"), local);
    let diff = materialize_with(&p, &ws).unwrap();
    assert!(!diff
        .removed
        .iter()
        .any(|path| path == "vendor-agents/hooks.json"));
    resync_workspace_with(&p, &ws).unwrap();
    assert_eq!(read(&inside_dir.join("hooks.json")), local);
}
