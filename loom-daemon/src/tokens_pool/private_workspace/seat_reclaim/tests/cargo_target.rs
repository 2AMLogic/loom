//! [`super::super::cargo_target`] (#17678): one keep case per rule, and every
//! data-loss fixture from the reviews of #17446 that can reach a checkout's
//! own `target/`. Each runs the whole seat pass twice, because a first pass
//! that only makes a dirty checkout look clean loses the files in the second.

use std::os::unix::fs::symlink;

use super::super::cargo_target::{free_idle_targets, IdleRule};
use super::*;

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
                   # This file is a cache directory tag created by cargo.\n\
                   # For information about cache directory tags see https://bford.info/cachedir/\n";
const WORK: &str = "only copy";

fn put(path: &Path, text: &str) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    path.to_path_buf()
}

/// A linked checkout named `name` with an ordinary built `target/`.
fn checkout(volume: &Volume, name: &str) -> PathBuf {
    let path = volume.worktree(name, true).canonicalize().unwrap();
    build(&path.join("target"));
    path
}

fn build(target: &Path) {
    put(&target.join("CACHEDIR.TAG"), TAG);
    for profile in ["debug", "release"] {
        for folder in [".fingerprint", "build", "deps", "incremental"] {
            put(&target.join(profile).join(folder).join("generated"), "output");
        }
    }
}

/// Ignore `pattern` in every checkout of the clone, without a tracked file.
fn ignore(volume: &Volume, pattern: &str) {
    std::fs::write(volume.repo().join(".git/info/exclude"), pattern).unwrap();
}

/// A volume that ignores `target/`, and one built checkout in it.
fn ignored() -> (Volume, PathBuf) {
    let volume = Volume::new();
    ignore(&volume, "target/\n");
    let path = checkout(&volume, "issue-1");
    (volume, path)
}

/// Two days on, so everything a fixture wrote is past every idle window.
fn later() -> DateTime<Utc> {
    Utc::now() + Duration::days(2)
}

/// One seat pass. `merged` offers the checkout for whole removal too, which
/// only its being dirty prevents.
fn pass(volume: &Volume, merged: bool) -> SeatReclaimOutcome {
    pass_with(volume, merged, &Budget(None), &open_handles)
}

/// The container's own probe needs every process on the machine to be
/// readable, which holds in a seat and not on a developer's or CI host.
fn open_handles(target: &Path) -> Option<bool> {
    crate::target_orphan_reclaim::production_open_handles(target)
}

fn pass_with(
    volume: &Volume,
    merged: bool,
    budget: &Budget,
    in_use: &dyn Fn(&Path) -> Option<bool>,
) -> SeatReclaimOutcome {
    let lookup = |_: &Path, _: &str, _: &str, _: &str| {
        if merged {
            PrAtHead::Merged(merged_days_ago(30))
        } else {
            PrAtHead::Open
        }
    };
    let args = args(86_400, 3600);
    seat_reclaim_with(&volume.root, &args, &lookup, &no_pr, later(), budget, in_use).unwrap()
}

fn targets_freed(outcome: &SeatReclaimOutcome) -> usize {
    let targets = outcome.removed.iter().filter(|item| item.kind == "target");
    targets.count()
}

/// Two passes leave `files` as they are, free no target, and say `reason`.
fn assert_kept(volume: &Volume, merged: bool, files: &[PathBuf], reason: &str) {
    let before: Vec<_> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
    // The short turn examines these targets before the worktree reap. Run
    // its gates on the original fixture as well as both periodic passes.
    for (round, budget) in [Budget::parse(Some("3600000")), Budget(None), Budget(None)]
        .iter()
        .enumerate()
    {
        let outcome = pass_with(volume, merged, budget, &open_handles);
        assert_eq!(targets_freed(&outcome), 0, "{reason}, pass {round}: {outcome:?}");
        if !reason.is_empty() {
            let said = outcome.trees_preserved.join("\n");
            assert!(said.contains(reason), "{reason}, pass {round}: {outcome:?}");
        }
        for (file, bytes) in files.iter().zip(&before) {
            let now = std::fs::read(file).ok();
            assert_eq!(now.as_ref(), Some(bytes), "{} after pass {round}", file.display());
        }
    }
}

/// A checkout with no other rule against it, whose `target` is changed by
/// `change`, keeps the files `change` returns.
fn keeps(reason: &str, change: impl FnOnce(&Path) -> Vec<PathBuf>) {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let mut files = change(&path);
    files.push(path.join("target/debug/deps/generated"));
    assert_kept(&volume, false, &files, reason);
}

// --- What is freed ------------------------------------------------------

/// Everything outside the four generated folders stays: the notes, rustdoc
/// pages and archives the reviews of #17446 found deleted.
#[test]
fn an_idle_ignored_target_is_freed_and_what_sits_beside_the_output_stays() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let target = path.join("target");
    let triple = target.join("x86_64-unknown-linux-gnu/release/deps/generated");
    build(&target.join("x86_64-unknown-linux-gnu"));
    build(&volume.repo().join("target"));
    let kept: Vec<PathBuf> = [
        "CACHEDIR.TAG",
        "review-notes.md",
        "manual-review/doc/field-notes.md",
        "doc/field-notes.md",
        "doc/api/review-notes.html",
        "debug/libbench_2026.a",
        "debug/libcalibration_notes.a",
        "debug/notes/deps/input.txt",
        "candidate/debug/deps/input.txt",
    ]
    .iter()
    .map(|name| put(&target.join(name), WORK))
    .collect();
    put(&target.join("CACHEDIR.TAG"), TAG);

    let outcome = pass(&volume, false);

    assert_eq!(targets_freed(&outcome), 2, "{outcome:?}");
    assert_eq!(outcome.bytes, 6 * 8 * 2);
    assert_eq!(outcome.bytes, outcome.scratch_bytes);
    let mut paths: Vec<_> = outcome.removed.iter().map(|r| r.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["repo/.loom/worktrees/issue-1/target", "repo/target"]);
    pass(&volume, false);
    for file in &kept {
        assert!(file.exists(), "{}", file.display());
    }
    assert!(triple.exists(), "other profile folders are not in scope");
    for profile in ["debug", "release"] {
        for folder in [".fingerprint", "build", "deps", "incremental"] {
            assert!(!target.join(profile).join(folder).exists());
        }
    }
}

/// The two-pass loss of #17446: the checkout is dirty and its PR merged, so
/// only its being dirty keeps it.
#[test]
fn freeing_a_target_leaves_a_dirty_checkout_as_dirty_as_it_was() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let draft = put(&path.join("draft.md"), WORK);
    let notes = put(&path.join("target/review-notes.md"), WORK);
    let status = raw_git(&path, &["status", "--porcelain", "-uall"]);

    assert_eq!(targets_freed(&pass(&volume, true)), 1);
    assert_eq!(raw_git(&path, &["status", "--porcelain", "-uall"]), status);
    let second = pass(&volume, true);
    assert_eq!(second.worktrees_removed, 0, "{second:?}");
    assert!(draft.exists() && notes.exists());
}

/// A real build, with a dependency and a build script, by the Cargo that
/// runs this test.
#[test]
fn the_output_of_a_real_cargo_build_is_freed_and_can_be_rebuilt() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    ignore(&volume, "target/\n");
    let path = volume.worktree("issue-1", true).canonicalize().unwrap();
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
    };
    let manifest = package("app") + "[dependencies]\nhelper = { path = \"helper\" }\n[workspace]\n";
    put(&path.join("Cargo.toml"), &manifest);
    put(&path.join("build.rs"), "fn main() {}\n");
    put(&path.join("src/main.rs"), "fn main() { helper::f() }\n");
    put(&path.join("helper/Cargo.toml"), &package("helper"));
    put(&path.join("helper/src/lib.rs"), "pub fn f() {}\n");
    let cargo = || {
        let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .current_dir(&path)
            .args(["build", "--offline", "--quiet", "--target-dir", "target"])
            .env_remove("CARGO_BUILD_TARGET")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    cargo();

    let outcome = pass(&volume, false);
    assert_eq!(targets_freed(&outcome), 1, "{outcome:?}");
    assert!(!path.join("target/debug/deps").exists());
    assert!(path.join("target/debug/app").exists(), "the finished binary stays");
    cargo();
    assert!(path.join("target/debug/deps").exists());
}

/// A finished binary is a hard link out of `deps`, so its space is not freed.
#[test]
fn only_the_bytes_that_come_back_are_counted() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let debug = path.join("target/debug");
    let linked = put(&debug.join("deps/app-1"), &"x".repeat(1000));
    std::fs::hard_link(&linked, debug.join("app")).unwrap();
    let inside = put(&debug.join("deps/lib-1"), &"x".repeat(100));
    std::fs::hard_link(&inside, debug.join("deps/lib-2")).unwrap();
    assert_eq!(pass(&volume, false).bytes, 6 * 8 + 100);
}

// --- What Git says ------------------------------------------------------

/// Git still prints the expected ignored entry using info/exclude when it
/// warns that it could not read the checkout's higher-priority rules.
#[test]
fn a_git_warning_keeps_the_target_even_on_success() {
    keeps("git status reported a diagnostic", |path| {
        symlink(".gitignore", path.join(".gitignore")).unwrap();
        vec![put(&path.join("target/debug/deps/notes.txt"), WORK)]
    });
}

#[test]
fn a_target_git_does_not_ignore_as_a_whole_is_kept() {
    let _fork = super::super::super::tests::fork_guard();
    for pattern in [
        "",
        "target/*\n",
        "target/debug/\ntarget/release/\n",
        "target/*\n!target/debug/\n",
        // The only file Git reports is generated output; the notes and the
        // tag are ignored. Removing that file made the checkout look clean.
        "review-notes.md\nCACHEDIR.TAG\nbuild/\nincremental/\n.fingerprint/\nrelease/\n",
    ] {
        let volume = Volume::new();
        ignore(&volume, pattern);
        let path = checkout(&volume, "issue-1");
        let files = [
            put(&path.join("target/review-notes.md"), WORK),
            path.join("target/debug/deps/generated"),
        ];
        // Not merged where everything inside is ignored: such a checkout is
        // clean, and removing it whole is not this pass's question.
        let merged = !matches!(pattern.lines().next(), Some("target/*"));
        assert_kept(&volume, merged, &files, "not ignored by Git as a whole");
    }
}

/// `git add -f` and what can become of the entry since: edited, staged only,
/// dropped from the index, or the whole index missing.
#[test]
fn a_tracked_file_in_target_keeps_it() {
    let _fork = super::super::super::tests::fork_guard();
    for case in ["edited", "staged", "unindexed", "no index", "hidden"] {
        let (volume, path) = ignored();
        let input = put(&path.join("target/debug/deps/input.txt"), "committed");
        raw_git(&path, &["add", "-f", "target/debug/deps/input.txt"]);
        if case != "staged" {
            raw_git(&path, &["commit", "-m", "input"]);
        }
        std::fs::write(&input, WORK).unwrap();
        match case {
            "unindexed" => {
                raw_git(&path, &["rm", "--cached", "-q", "target/debug/deps/input.txt"]);
            }
            "no index" => {
                let index = raw_git(&path, &["rev-parse", "--git-path", "index"]);
                std::fs::remove_file(path.join(index)).unwrap();
            }
            "hidden" => {
                raw_git(
                    &path,
                    &[
                        "update-index",
                        "--assume-unchanged",
                        "target/debug/deps/input.txt",
                    ],
                );
            }
            _ => {}
        }
        let reason = match case {
            "no index" => "no index",
            _ => "tracked by Git",
        };
        assert_kept(&volume, true, &[input], reason);
    }
}

/// A submodule at `target` whose own `.git` is gone: only the outer index or
/// `HEAD` still says these files belong to another repository.
#[test]
fn a_gitlink_at_target_keeps_it_without_its_git_directory() {
    let _fork = super::super::super::tests::fork_guard();
    for only_in_head in [false, true] {
        let (volume, path) = ignored();
        let tip = raw_git(&path, &["rev-parse", "HEAD"]);
        let gitlink = format!("160000,{tip},target");
        raw_git(&path, &["update-index", "--add", "--cacheinfo", &gitlink]);
        raw_git(&path, &["commit", "-m", "submodule"]);
        if only_in_head {
            raw_git(&path, &["update-index", "--force-remove", "target"]);
        }
        let input = put(&path.join("target/debug/deps/input.txt"), WORK);
        assert_kept(&volume, true, &[input], "tracked by Git");
    }
}

/// A `target/` inside a submodule is another repository's, with or without
/// the submodule's gitfile. It is not at a checkout root, so nothing looks.
#[test]
fn a_submodules_own_target_is_never_a_candidate() {
    let _fork = super::super::super::tests::fork_guard();
    for gitfile in [true, false] {
        let (volume, path) = ignored();
        std::fs::remove_dir_all(path.join("target")).unwrap();
        let vendor = path.join("vendor");
        std::fs::create_dir(&vendor).unwrap();
        raw_git(&vendor, &["init", "-q", "-b", "main"]);
        configure(&vendor);
        build(&vendor.join("target"));
        let input = put(&vendor.join("target/debug/deps/input.txt"), "committed");
        raw_git(&vendor, &["add", "-f", "."]);
        raw_git(&vendor, &["commit", "-m", "vendor"]);
        let tip = raw_git(&vendor, &["rev-parse", "HEAD"]);
        let gitlink = format!("160000,{tip},vendor");
        raw_git(&path, &["update-index", "--add", "--cacheinfo", &gitlink]);
        raw_git(&path, &["commit", "-m", "submodule"]);
        std::fs::write(&input, WORK).unwrap();
        if !gitfile {
            std::fs::rename(vendor.join(".git"), volume.root.join("moved-git")).unwrap();
        }
        assert_kept(&volume, false, &[input], "");
    }
}

/// The checkout's own metadata has to resolve to the checkout itself.
#[test]
fn a_checkout_git_resolves_elsewhere_is_kept() {
    let _fork = super::super::super::tests::fork_guard();
    // `core.worktree` names another directory.
    let (volume, path) = ignored();
    let elsewhere = volume.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    raw_git(&path, &["config", "extensions.worktreeConfig", "true"]);
    let to = elsewhere.to_string_lossy().into_owned();
    raw_git(&path, &["config", "--worktree", "core.worktree", &to]);
    let input = put(&path.join("target/debug/deps/input.txt"), WORK);
    let entry = |path: &Path| repository::WorktreeEntry {
        path: path.to_path_buf(),
        locked: false,
        head: None,
        branch: None,
    };
    let kept = free_directly(&volume.repo(), entry(&path));
    assert!(kept.contains("resolves the checkout to another directory"), "{kept}");

    // The gitfile is gone, so Git answers for the clone around it.
    let (volume, path) = ignored();
    std::fs::remove_file(path.join(".git")).unwrap();
    let kept = free_directly(&volume.repo(), entry(&path));
    assert!(kept.contains("registration cannot be verified"), "{kept}");
    assert!(input.exists() && path.join("target/debug/deps/generated").exists());
}

/// Every form of Git metadata inside, at any depth: nothing in the checkout's
/// own index or status mentions the repository or its unpublished work.
#[test]
fn git_metadata_inside_target_keeps_it() {
    for (at, form) in [
        ("target", "init"),
        ("target/debug", "init"),
        ("target/candidate", "init"),
        ("target/debug/deps/tool", "init"),
        ("target/debug/deps/tool", "bare"),
        ("target/debug/deps/tool", "commondir"),
        ("target/debug/deps/tool", "gitfile"),
        ("target/debug/deps/tool", "external worktree"),
    ] {
        keeps("holds a Git repository", |path| {
            let dir = path.join(at);
            std::fs::create_dir_all(&dir).unwrap();
            let input = put(&dir.join("input.txt"), "committed");
            match form {
                "bare" => drop(raw_git(&dir, &["init", "-q", "--bare"])),
                "commondir" => {
                    put(&dir.join("HEAD"), "ref: refs/heads/main\n");
                    put(&dir.join("commondir"), "/nowhere\n");
                }
                "gitfile" => drop(put(&dir.join(".git"), "gitdir: /nowhere\n")),
                _ => {
                    raw_git(&dir, &["init", "-q", "-b", "main"]);
                    configure(&dir);
                    raw_git(&dir, &["add", "-f", "input.txt"]);
                    raw_git(&dir, &["commit", "-m", "input"]);
                }
            }
            if form == "external worktree" {
                let outside = path.join("outside");
                std::fs::create_dir(&outside).unwrap();
                raw_git(&dir, &["config", "core.worktree", &outside.to_string_lossy()]);
            }
            std::fs::write(&input, WORK).unwrap();
            vec![input]
        });
    }
}

#[test]
fn a_registered_checkout_inside_target_keeps_it_even_without_its_gitfile() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let inner = path.join("target/debug/deps/inner");
    raw_git(&path, &["worktree", "add", "--detach", &inner.to_string_lossy()]);
    raw_git(&path, &["worktree", "lock", &inner.to_string_lossy()]);
    let draft = put(&inner.join("draft.md"), WORK);
    std::fs::remove_file(inner.join(".git")).unwrap();
    assert_kept(&volume, false, &[draft], "contains a registered worktree");
}

// --- What the folder is -------------------------------------------------

#[test]
fn only_a_tag_cargo_wrote_counts() {
    let pytest = TAG.replace("created by cargo", "created by pytest");
    let huge = format!("{TAG}{}", "#".repeat(8192));
    for text in [
        "",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
        &pytest,
        &huge,
    ] {
        keeps("no CACHEDIR.TAG written by Cargo", |path| {
            vec![put(&path.join("target/CACHEDIR.TAG"), text)]
        });
    }
    keeps("no CACHEDIR.TAG written by Cargo", |path| {
        let tag = path.join("target/CACHEDIR.TAG");
        std::fs::rename(&tag, path.join("target/real-tag")).unwrap();
        symlink("real-tag", tag).unwrap();
        vec![path.join("target/real-tag")]
    });
    keeps("no CACHEDIR.TAG written by Cargo", |path| {
        let tag = path.join("target/CACHEDIR.TAG");
        std::fs::remove_file(&tag).unwrap();
        // Opening a FIFO for reading waits for a writer that never comes.
        assert!(Command::new("mkfifo").arg(&tag).status().unwrap().success());
        Vec::new()
    });
}

/// A link at any level leads to files that are not this checkout's.
#[test]
fn nothing_is_removed_through_a_symlink() {
    let _fork = super::super::super::tests::fork_guard();
    for link in ["target", "target/debug", "target/debug/deps"] {
        let (volume, path) = ignored();
        ignore(&volume, "target\n");
        let shared = volume.root.join("shared");
        let link = path.join(link);
        std::fs::rename(&link, &shared).unwrap();
        symlink(&shared, &link).unwrap();
        let input = put(&shared.join("input.txt"), WORK);
        let listing = |dir: &Path| crate::fs_util::newest_mtime_and_size(dir).unwrap();
        let before = listing(&shared);
        pass(&volume, false);
        pass(&volume, false);
        assert!(input.exists());
        assert_eq!(listing(&shared), before, "{}", link.display());
        assert!(link.symlink_metadata().unwrap().is_symlink());
    }
}

// --- Idle ---------------------------------------------------------------

#[test]
fn a_recent_write_anywhere_in_target_keeps_it() {
    keeps("used recently", |path| {
        // A recursive walk that holds its parents open misses this file
        // under a low descriptor limit.
        let deep = path.join("target/debug/build").join("d/".repeat(48));
        let fresh = put(&deep.join("generated.rs"), WORK);
        set_mtime(&fresh, later() - Duration::hours(2));
        vec![fresh]
    });
}

#[test]
fn a_subsecond_future_write_is_fresh_even_at_a_zero_age_floor() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let file = path.join("target/debug/deps/generated");
    set_mtime(&file, later());
    let written = DateTime::<Utc>::from(file.metadata().unwrap().modified().unwrap());
    let run = |now| {
        seat_reclaim_with(
            &volume.root,
            &args(0, 3600),
            &|_, _, _, _| PrAtHead::Open,
            &no_pr,
            now,
            &Budget(None),
            &|_| Some(false),
        )
        .unwrap()
    };
    for _ in 0..2 {
        let outcome = run(written - Duration::milliseconds(500));
        assert_eq!(targets_freed(&outcome), 0, "{outcome:?}");
        assert!(outcome.trees_preserved.join("\n").contains("used recently"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "output");
    }
    assert_eq!(targets_freed(&run(written)), 1);
}

#[test]
fn an_incomplete_age_scan_keeps_the_target() {
    use std::os::unix::fs::PermissionsExt;

    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let hidden = path.join("target/debug/build/hidden");
    let fresh = put(&hidden.join("draft"), WORK);
    set_mtime(&fresh, later() - Duration::hours(2));
    let original = hidden.metadata().unwrap().permissions();
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = std::fs::read_dir(&hidden).is_err();
    let outcome = pass(&volume, false);
    std::fs::set_permissions(&hidden, original).unwrap();
    let reason = if unreadable {
        "age scan incomplete"
    } else {
        "used recently"
    };
    assert!(outcome.trees_preserved.join("\n").contains(reason), "{outcome:?}");
    assert_eq!(targets_freed(&outcome), 0);
    assert_eq!(std::fs::read_to_string(fresh).unwrap(), WORK);
}

#[test]
fn a_checkout_someone_is_editing_keeps_its_target() {
    keeps("checkout in use", |path| {
        let source = put(&path.join("src/main.rs"), WORK);
        set_mtime(&source, later() - Duration::minutes(5));
        vec![source]
    });
}

#[test]
fn a_locked_checkout_keeps_its_target() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    raw_git(&path, &["worktree", "lock", &path.to_string_lossy()]);
    assert_kept(&volume, true, &[path.join("target/debug/deps/generated")], "");
}

#[test]
fn a_stale_registration_cannot_bypass_a_checkout_lock() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    raw_git(&path, &["worktree", "lock", &path.to_string_lossy()]);
    volume.worktree("stale", true);
    // Both registrations now name the locked checkout. Its .git file
    // still points back to the locked row.
    put(
        &volume.repo().join(".git/worktrees/stale/gitdir"),
        &format!("{}/.git\n", path.display()),
    );
    let entries = repository::worktree_entries(&volume.repo()).unwrap();
    let matching: Vec<_> = entries.iter().filter(|e| e.path == path).collect();
    assert_eq!(matching.len(), 2);
    assert_ne!(matching[0].locked, matching[1].locked);
    assert_kept(&volume, false, &[path.join("target/debug/deps/generated")], "ambiguous");
}

#[test]
fn a_bare_owners_registration_protects_the_same_checkout_in_a_recorded_clone() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let bare = volume.root.join("work/team.git");
    raw_git(&volume.repo(), &["clone", "--bare", ".", bare.to_str().unwrap()]);
    let stale = volume.root.join("stale");
    raw_git(
        &bare,
        &[
            "worktree",
            "add",
            "--lock",
            "--detach",
            stale.to_str().unwrap(),
        ],
    );

    // The bare owner's locked row points through an alias to the ordinary
    // unlocked checkout. The checkout's gitfile still verifies for its clone.
    let alias = volume.root.join("alias");
    symlink(&path, &alias).unwrap();
    put(&bare.join("worktrees/stale/gitdir"), &format!("{}/.git\n", alias.display()));
    assert!(repository::bare_worktree_entries(&bare)
        .unwrap()
        .iter()
        .any(|entry| entry.locked && entry.path.canonicalize().unwrap() == path));
    let file = path.join("target/debug/deps/generated");
    assert_kept(&volume, false, std::slice::from_ref(&file), "ambiguous");

    // The primary checkout is an ancestor of the protected path, but its
    // own target contains no registration.
    build(&volume.repo().join("target"));
    assert_eq!(targets_freed(&pass(&volume, false)), 1);
    assert!(!volume.repo().join("target/debug/deps").exists());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "output");
}

#[test]
fn a_file_another_process_has_open_keeps_the_target() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let open = path.join("target/debug/deps/generated");
    let mut holder = Command::new("sleep")
        .arg("300")
        .stdin(std::fs::File::open(&open).unwrap())
        .spawn()
        .unwrap();
    let kept =
        std::panic::catch_unwind(|| assert_kept(&volume, false, &[open], "a process uses it"));
    holder.kill().unwrap();
    holder.wait().unwrap();
    kept.unwrap();
    assert_eq!(targets_freed(&pass(&volume, false)), 1);
}

#[test]
fn an_unanswered_process_check_keeps_the_target() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let outcome = pass_with(&volume, false, &Budget(None), &|_| None);
    assert_eq!(targets_freed(&outcome), 0);
    let said = outcome.trees_preserved.join("\n");
    assert!(said.contains("cannot be ruled out"), "{said}");
    assert!(path.join("target/debug/deps/generated").exists());
}

/// The budget runs out in the last question asked before a removal.
#[test]
fn a_budget_spent_during_inspection_starts_no_removal() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let deadline = Instant::now() + std::time::Duration::from_secs(20);
    let outcome = pass_with(&volume, false, &Budget(Some(deadline)), &|_| {
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        Some(false)
    });
    assert!(outcome.budget_exhausted);
    assert_eq!(targets_freed(&outcome), 0, "{outcome:?}");
    assert!(outcome.trees_preserved.is_empty(), "every rule held: {outcome:?}");
    assert!(path.join("target/debug/.fingerprint/generated").exists());
}

#[test]
fn a_budget_spent_measuring_a_folder_stops_before_its_removal() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    for nth in [1, 2] {
        let outcome = pass_with(&volume, false, &spent_while_measuring(nth), &|_| Some(false));
        assert!(outcome.budget_exhausted, "{outcome:?}");
        assert_eq!(targets_freed(&outcome), nth - 1);
        assert_eq!(outcome.scratch_bytes, ((nth - 1) * "output".len()) as u64);
        assert_eq!(path.join("target/debug/.fingerprint/generated").exists(), nth == 1);
        assert!(path.join("target/debug/build/generated").exists());
    }
}

// --- Inherited Git settings ---------------------------------------------

/// Offer one checkout to the target pass alone, and return why it was kept,
/// or `freed`.
fn free_directly(clone: &Path, entry: repository::WorktreeEntry) -> String {
    let clone = clone.canonicalize().unwrap();
    let root = clone.parent().unwrap().to_path_buf();
    let volume = VolumeInventory {
        clones: vec![VolumeClone {
            path: clone,
            repository: String::new(),
            identity_record: root.join("identity.json"),
            is_primary: true,
            entries: vec![entry],
        }],
        bare_registrations: BTreeSet::new(),
        unattributed: Vec::new(),
        has_unresolved_locked_checkout: false,
    };
    let rule = IdleRule {
        max_age_secs: 86_400,
        now: later(),
        budget: &Budget(None),
        in_use: &open_handles,
    };
    let mut outcome = SeatReclaimOutcome::default();
    free_idle_targets(
        &root,
        &volume,
        &BTreeSet::new(),
        &rule,
        &mut Progress::default(),
        &mut outcome,
    );
    match targets_freed(&outcome) {
        0 => outcome.trees_preserved.join("\n"),
        _ => "freed".into(),
    }
}

const CLONE_ENV: &str = "LOOM_TEST_CARGO_TARGET_CLONE";
const CHECKOUT_ENV: &str = "LOOM_TEST_CARGO_TARGET_CHECKOUT";

/// Not a test of its own: the child [`inherited_git_settings_change_no_answer`]
/// starts under each setting, so this process's environment stays untouched.
#[test]
fn inherited_git_settings_child() {
    let (Some(clone), Some(path)) = (std::env::var_os(CLONE_ENV), std::env::var_os(CHECKOUT_ENV))
    else {
        return;
    };
    let entry = repository::WorktreeEntry {
        path: path.into(),
        locked: false,
        head: None,
        branch: None,
    };
    println!("verdict: {}", free_directly(Path::new(&clone), entry));
}

/// `GIT_LITERAL_PATHSPECS=1` made #17446 read its pathspecs as file names and
/// take the empty listing for proof. The others name another repository,
/// directory or index, here one that tracks nothing and ignores everything.
#[test]
fn inherited_git_settings_change_no_answer() {
    let _fork = super::super::super::tests::fork_guard();
    let decoy = tempfile::tempdir().unwrap();
    raw_git(decoy.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(decoy.path().join(".git/info/exclude"), "*\n").unwrap();
    configure(decoy.path());
    raw_git(decoy.path(), &["commit", "--allow-empty", "-m", "empty"]);
    let decoy_git = decoy.path().join(".git").to_string_lossy().into_owned();
    let decoy_index = format!("{decoy_git}/index");
    let excludes = format!("{decoy_git}/info/exclude");
    let settings: &[&[(&str, &str)]] = &[
        &[("GIT_LITERAL_PATHSPECS", "1")],
        &[("GIT_GLOB_PATHSPECS", "1"), ("GIT_ICASE_PATHSPECS", "1")],
        &[("GIT_DIR", &decoy_git)],
        &[("GIT_DIR", &decoy_git), ("GIT_WORK_TREE", ".")],
        &[("GIT_INDEX_FILE", &decoy_index)],
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.excludesFile"),
            ("GIT_CONFIG_VALUE_0", &excludes),
        ],
    ];
    for setting in settings {
        for (case, expected) in [
            ("tracked", "tracked by Git"),
            ("reported", "not ignored by Git as a whole"),
            ("ordinary", "freed"),
        ] {
            let (volume, path) = ignored();
            let input = put(&path.join("target/debug/deps/input.txt"), WORK);
            match case {
                "tracked" => drop(raw_git(&path, &["add", "-f", "target/debug/deps/input.txt"])),
                "reported" => ignore(&volume, "CACHEDIR.TAG\n"),
                _ => {}
            }
            let me = std::thread::current().name().unwrap().to_owned();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{me}_child").replace("_change_no_answer", ""),
                    "--nocapture",
                ])
                .env(CLONE_ENV, volume.repo())
                .env(CHECKOUT_ENV, &path)
                .envs(setting.iter().copied())
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{setting:?} {case}: {said}");
            assert!(said.contains("verdict: "), "the child did not run: {said}");
            assert!(said.contains(expected), "{setting:?} {case}: {said}");
            assert_eq!(input.exists(), case != "ordinary", "{setting:?} {case}");
        }
    }
}

/// AC 1 & AC 4 (#17445): preserved detached-HEAD `pr-<N>` worktrees under
/// `<clone>/.loom/worktrees/<slug>/*/target` (both in the primary `repo` and in
/// an additional `work/<slug>` clone) have their content-verified Cargo build
/// folders reaped with `kind == "target"`, while the detached worktree, its
/// checkout, its parent clone, and both tracked and untracked user files stay.
#[test]
fn preserved_detached_pr_worktrees_lose_idle_cargo_targets_and_keep_checkouts_and_user_files() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    ignore(&volume, ".loom/worktrees/\ntarget/\n");
    let slug = "acme-widget-01234567";
    let (extra_clone, extra_record, _) = volume.additional_clone(slug);
    std::fs::write(extra_clone.join(".git/info/exclude"), ".loom/worktrees/\ntarget/\n").unwrap();
    set_mtime(&extra_record, Utc::now() - Duration::days(40));

    let mut preserved_files = Vec::new();
    for (clone, wt_rel) in [
        (volume.repo(), ".loom/worktrees/repo/pr-9"),
        (extra_clone.clone(), &format!(".loom/worktrees/{slug}/pr-42")),
    ] {
        let wt = clone.join(wt_rel);
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        raw_git(&clone, &["worktree", "add", "--detach", wt.to_str().unwrap()]);
        build(&wt.join("target"));
        let binary = put(&wt.join("target/debug/app-bin"), WORK);
        let target_note = put(&wt.join("target/review-notes.md"), WORK);
        let user_note = put(&wt.join("handback.md"), WORK);
        let tracked = wt.join("fixture");
        preserved_files.extend([wt.clone(), binary, target_note, user_note, tracked]);
    }

    let first = pass(&volume, true);
    assert_eq!(targets_freed(&first), 2, "{first:?}");
    assert_eq!(first.worktrees_removed, 0, "detached pr-<N> worktrees stay: {first:?}");
    assert_eq!(first.trees_removed + first.clones_removed, 0, "clone with worktree stays");
    assert!(
        first
            .preserved
            .iter()
            .filter(|r| r.as_str() == "detached HEAD (unnamed work)")
            .count()
            == 2,
        "{first:?}"
    );
    let mut paths: Vec<_> = first
        .removed
        .iter()
        .map(|item| {
            assert_eq!(item.kind, "target");
            item.path.as_str()
        })
        .collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            "repo/.loom/worktrees/repo/pr-9/target",
            "work/acme-widget-01234567/.loom/worktrees/acme-widget-01234567/pr-42/target",
        ]
    );

    // A second pass still preserves both worktrees and every user file.
    let second = pass(&volume, true);
    assert_eq!(targets_freed(&second), 0);
    assert_eq!(second.worktrees_removed, 0);
    for kept in &preserved_files {
        assert!(kept.exists(), "{} must survive across passes", kept.display());
    }
    for (clone, wt_rel) in [
        (volume.repo(), ".loom/worktrees/repo/pr-9"),
        (extra_clone, &format!(".loom/worktrees/{slug}/pr-42")),
    ] {
        for profile in ["debug", "release"] {
            for folder in [".fingerprint", "build", "deps", "incremental"] {
                assert!(!clone
                    .join(wt_rel)
                    .join("target")
                    .join(profile)
                    .join(folder)
                    .exists());
            }
        }
    }
}

#[test]
fn a_short_turn_reclaims_cargo_output_before_a_worktree_lookup_spends_the_window() {
    let _fork = super::super::super::tests::fork_guard();
    let (volume, path) = ignored();
    let budget = spent_while_measuring(100);
    let lookup = |_: &Path, _: &str, _: &str, _: &str| {
        assert!(!path.join("target/debug/deps").exists());
        SCRIPTED_BUDGET.set(Some((budget.0.unwrap(), 0)));
        PrAtHead::Merged(merged_days_ago(30))
    };
    let outcome = seat_reclaim_with(
        &volume.root,
        &args(86400, 3600),
        &lookup,
        &no_pr,
        later(),
        &budget,
        &|_| Some(false),
    )
    .unwrap();
    assert_eq!(targets_freed(&outcome), 1, "{outcome:?}");
    assert!(outcome.budget_exhausted && !outcome.completed_pass());
    assert!(path.is_dir(), "the lookup spent the deadline before worktree removal");
}

#[test]
fn periodic_reclaim_continues_after_an_undeletable_cargo_target() {
    use std::os::unix::fs::PermissionsExt;

    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    ignore(&volume, "target/\n");
    let first = checkout(&volume, "issue-a");
    let second = checkout(&volume, "issue-b");
    let blocked = first.join("target/debug/.fingerprint");
    let independent = second.join("target/debug/.fingerprint/generated");
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500)).unwrap();

    let bounded = pass_with(&volume, false, &Budget::parse(Some("60000")), &|_| Some(false));
    let independent_survived_turn = independent.exists();
    let periodic = pass_with(&volume, false, &Budget(None), &|_| Some(false));
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(bounded.scratch_scanned, 1, "{bounded:?}");
    assert!(independent_survived_turn);
    assert_eq!(periodic.scratch_scanned, 2, "{periodic:?}");
    assert_eq!(targets_freed(&periodic), 1);
    assert!(!independent.exists());
    assert!(blocked.join("generated").exists());
    for outcome in [bounded, periodic] {
        assert!(!outcome.completed_pass());
        assert!(outcome.cleanup_error.unwrap().contains("issue-a/target"));
    }
}

/// Each child opens the existing volume and tmpfs checkpoint from scratch.
/// Its fake PR and activity probes spend the same budget as file sizing.
#[test]
fn resume_verb_child() {
    let Some(fixture) = std::env::var_os("LOOM_TEST_RECLAIM_RESUME_VOLUME") else {
        return;
    };
    let fixture = Path::new(&fixture);
    let root = fixture.join("volume");
    let budget = spent_while_measuring(2);
    let mode = std::env::var("LOOM_TEST_RECLAIM_MODE").unwrap();
    let outcome = super::super::seat_reclaim_in(
        &root,
        &fixture.join("tmp"),
        &fixture.join("uv"),
        &args(86_400, 3600),
        &|_, _, _, _| {
            removal_measured(&budget);
            PrAtHead::Open
        },
        &no_pr,
        Utc::now() + Duration::days(10),
        &budget,
        &|target| {
            if mode == "interrupt" && target.ends_with("issue-b/target") {
                std::process::exit(75);
            }
            removal_measured(&budget);
            Some(true)
        },
    )
    .unwrap();
    println!("RECLAIM_REPORT {}", serde_json::to_string(&outcome).unwrap());
}

fn resume_verb(fixture: &Path, mode: &str) -> Option<SeatReclaimOutcome> {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["::cargo_target::resume_verb_child", "--nocapture"])
        .env("LOOM_TEST_RECLAIM_RESUME_VOLUME", fixture)
        .env("LOOM_TEST_RECLAIM_MODE", mode)
        .output()
        .unwrap();
    if child.status.code() == Some(75) {
        return None;
    }
    assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stderr));
    let stdout = String::from_utf8(child.stdout).unwrap();
    Some(
        serde_json::from_str(
            stdout
                .split_once("RECLAIM_REPORT ")
                .unwrap()
                .1
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap(),
    )
}

#[test]
fn fresh_short_verbs_reach_every_phase_and_retry_a_lost_report_with_live_gates() {
    use std::os::unix::fs::PermissionsExt;
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let fixture = volume._temp.path();
    let tmp = fixture.join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    ignore(&volume, "target/\n");
    let first = checkout(&volume, "issue-a");
    let second = checkout(&volume, "issue-b");
    let last = checkout(&volume, "issue-c");
    let scratch = put(&volume.root.join("cache/judge-7"), "step");
    let pytest = put(&tmp.join("pytest-of-loom/pytest-1/test/output"), "pytest");
    let (clone, _, _) = volume.additional_clone("idle-01234567");
    let leftover = put(&volume.root.join("work/.removing-gone/output"), "residue");
    let cache = volume.root.join("cache/uv");
    put(&cache.join("CACHEDIR.TAG"), TAG);
    let cached = put(&cache.join("wheels-v1/wheel"), "wheel");
    let uv = put(&fixture.join("uv"), "#!/bin/sh\nunlink \"$5/wheels-v1/wheel\"\n");
    std::fs::set_permissions(uv, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(resume_verb(fixture, "interrupt").is_none());
    raw_git(&volume.repo(), &["worktree", "lock", second.to_str().unwrap()]);
    let draft = put(&last.join("draft"), "uncommitted");
    let mut inspected = Vec::new();
    let mut reports = Vec::new();
    for _ in 0..16 {
        let report = resume_verb(fixture, "continue").unwrap();
        inspected.extend(report.trees_preserved.iter().cloned());
        let complete = report.completed_pass();
        assert!(complete || report.budget_exhausted, "{report:?}");
        reports.push(report);
        if complete {
            break;
        }
    }
    assert!(reports.len() > 1 && reports.last().unwrap().completed_pass(), "{reports:?}");
    assert!(
        !inspected.iter().any(|reason| reason.contains("issue-a")),
        "completed before timeout: {inspected:?}"
    );
    assert!(
        inspected
            .iter()
            .any(|reason| reason.contains("issue-b") && reason.contains("locked")),
        "{inspected:?}"
    );
    assert!(
        inspected
            .iter()
            .any(|reason| reason.contains("issue-c") && reason.contains("process")),
        "{inspected:?}"
    );
    assert_eq!(reports.iter().map(|r| r.worktrees_scanned).sum::<usize>(), 3);
    assert!(reports
        .iter()
        .flat_map(|r| &r.preserved)
        .any(|r| r.contains("uncommitted changes")));
    for checkout in [first, second, last] {
        assert!(checkout.join("target/debug/deps/generated").exists());
    }
    assert_eq!(std::fs::read_to_string(draft).unwrap(), "uncommitted");
    for removed in [scratch, pytest, leftover, cached] {
        assert!(!removed.exists(), "{removed:?}");
    }
    assert!(repository::is_tree_evicted(&clone));
}

#[test]
fn a_deadline_between_worktrees_and_clones_retries_the_clone_with_current_state() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    volume.worktree("last", true);
    let (clone, _, _) = volume.additional_clone("idle-01234567");
    let tmp = tempfile::tempdir().unwrap();
    let run = |budget: &Budget, lookup: &PrLookup<'_>| {
        super::super::seat_reclaim_in(
            &volume.root,
            tmp.path(),
            Path::new("__no_uv__"),
            &args(86_400, 3600),
            lookup,
            &no_pr,
            Utc::now() + Duration::days(10),
            budget,
            &|_| Some(false),
        )
        .unwrap()
    };
    let budget = spent_while_measuring(1);
    let first = run(&budget, &|_, _, _, _| {
        removal_measured(&budget);
        PrAtHead::Open
    });
    assert!(first.budget_exhausted && first.pass_complete == Some(false));
    assert_eq!(first.worktrees_scanned, 1);
    assert_eq!(first.trees_scanned, 0);
    let draft = put(&clone.join("draft.txt"), "only copy");
    let next = run(&Budget::parse(Some("60000")), &|_, _, _, _| {
        panic!("completed worktree lookup ran twice")
    });
    assert!(next.completed_pass(), "{next:?}");
    assert_eq!(next.worktrees_scanned, 0);
    assert_eq!(next.trees_scanned, 1);
    assert_eq!(next.trees_removed, 0);
    assert_eq!(std::fs::read_to_string(draft).unwrap(), "only copy");
}

#[test]
fn a_clone_removal_that_fails_after_its_rename_stays_owed_until_the_residue_is_gone() {
    use std::os::unix::fs::PermissionsExt;
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (clone, record, _) = volume.additional_clone("idle-01234567");
    let tmp = tempfile::tempdir().unwrap();
    let residue = volume.root.join("work/.removing-idle-01234567");
    let run = || {
        let mut args = args(86_400, 3600);
        args.clone_remove_after_secs = 3600;
        super::super::seat_reclaim_in(
            &volume.root,
            tmp.path(),
            Path::new("__no_uv__"),
            &args,
            &|_, _, _, _| PrAtHead::NoPr,
            &no_pr,
            Utc::now() + Duration::days(10),
            &Budget::parse(Some("60000")),
            &|_| Some(false),
        )
        .unwrap()
    };
    assert_eq!(run().trees_removed, 1);
    let identity = record.parent().unwrap();
    std::fs::set_permissions(identity, std::fs::Permissions::from_mode(0o500)).unwrap();
    let failed = run();
    std::fs::set_permissions(identity, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(failed.clones_failed, 1, "{failed:?}");
    assert!(failed.pass_complete == Some(false) && !clone.exists() && residue.exists());

    let retry = run();
    assert!(retry.completed_pass(), "{retry:?}");
    assert!(!residue.exists(), "completion means the removal finished");
}
