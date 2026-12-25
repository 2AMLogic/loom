//! #11193: agent-chosen cargo target dirs (`.loom-target/`,
//! `.loom/target-doctor-<N>/`, ...) in kept and merged worktrees.
//!
//! Two decisions are pinned separately: the `pr-<N>` removal classifier (a
//! proven build tree no longer counts as untracked user work, and every other
//! gate still holds), and the artifact-only reclaim (a proven, owned, idle,
//! contained, untracked root goes; anything else stays with a reason).
//! `#[serial]` because `enumerate_worktree_dirs` reads `LOOM_WORKTREE_ROOT`.

use super::*;
use crate::generated_artifact::build_tree::tests::{
    build_script_output, cargo_tree, host_triple, mixed_tree, real_cargo_tree, real_quiet_tree,
    real_toolchains, rustdoc_output, seeded_repo, write, Layout, Saved, Toolchain,
};
use crate::test_git_helpers::run as git;
use crate::worktree_ops::clean::{classify_pr_worktree, production_pr_probes, PrWorktreeProbes};
use crate::worktree_ops::safety::InUseMarker;
use serial_test::serial;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;

fn no_handles(_: &Path) -> Option<bool> {
    Some(false)
}

fn no_executables(_: &Path) -> Vec<LiveExecutable> {
    Vec::new()
}

fn one_volume(_: &Path) -> Option<u64> {
    Some(1)
}

fn probes<'a>(
    open_handles: &'a dyn Fn(&Path) -> Option<bool>,
    executing_within: &'a dyn Fn(&Path) -> Vec<LiveExecutable>,
) -> ArtifactProbes<'a> {
    ArtifactProbes {
        open_handles,
        executing_within,
        volume: &one_volume,
        euid: current_euid(),
    }
}

fn open_issue(_: &Path, _: u32) -> WorktreeDecision {
    WorktreeDecision::SkipIssueNotClosed("OPEN".to_string())
}

fn open_pr(_: &Path, _: u32) -> WorktreeDecision {
    WorktreeDecision::SkipPrOpen
}

fn class<'a>(
    prefix: &'static str,
    classify: &'a dyn Fn(&Path, u32) -> WorktreeDecision,
) -> WorktreeClass<'a> {
    let parse_name: &dyn Fn(&str) -> Option<u32> = if prefix == "issue" {
        &crate::worktree_ops::naming::issue_from_worktree
    } else {
        &crate::worktree_ops::naming::pr_from_worktree
    };
    WorktreeClass {
        prefix,
        parse_name,
        classify,
    }
}

/// A Loom-managed git worktree at `<root>/.loom/worktrees/<name>`.
fn managed_worktree(root: &Path, name: &str) -> PathBuf {
    let wt = root.join(".loom/worktrees").join(name);
    fs::create_dir_all(&wt).unwrap();
    seeded_repo(&wt);
    write(&wt.join(".loom-managed"), b"");
    wt.canonicalize().unwrap()
}

fn reasons(report: &ReclaimReport) -> BTreeMap<String, String> {
    report
        .kept
        .iter()
        .map(|(a, why)| (a.name.clone(), why.clone()))
        .collect()
}

#[test]
#[serial]
fn both_kept_classes_reclaim_proven_build_roots_regardless_of_name() {
    for (prefix, name, classify) in [
        ("issue", "issue-7", &open_issue as &dyn Fn(&Path, u32) -> WorktreeDecision),
        ("pr", "pr-8", &open_pr),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = managed_worktree(tmp.path(), name);
        cargo_tree(&wt.join(".loom/target-doctor-1"));
        cargo_tree(&wt.join(".loom-target"));
        mixed_tree(&wt.join(".cargo-target-x"));
        write(&wt.join("target-plain/debug/x.o"), b"untagged");
        write(&wt.join("src/lib.rs"), b"pub fn f() {}");

        let report = reclaim_kept(
            tmp.path(),
            &class(prefix, classify),
            false,
            Duration::ZERO,
            &probes(&no_handles, &no_executables),
            &never_stop,
        );

        let removed: Vec<&str> = report.removed.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(removed.len(), 2, "{prefix}: {removed:?}");
        assert!(removed.contains(&".loom-target") && removed.contains(&".loom/target-doctor-1"));
        assert!(report
            .removed
            .iter()
            .all(|a| a.class == prefix && a.bytes > 0));
        assert!(!wt.join(".loom-target").exists() && !wt.join(".loom/target-doctor-1").exists());
        assert!(wt.join(".loom").is_dir(), "only the build root goes, not its parent");
        // Mixed content survives with an explicit reason; untagged is ignored.
        assert!(wt.join(".cargo-target-x/notes.rs").exists());
        let why = &reasons(&report)[".cargo-target-x"];
        assert!(why.contains("not a proven cargo build tree"), "{why}");
        assert!(wt.join("target-plain/debug/x.o").exists());
        assert!(wt.join("src/lib.rs").exists() && wt.join("tracked.txt").exists());
    }
}

#[test]
#[serial]
fn unsafe_roots_are_kept_with_an_explicit_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = managed_worktree(tmp.path(), "issue-9");
    let outside = tmp.path().join("outside-tree");
    cargo_tree(&outside);
    symlink(&outside, wt.join(".loom-target")).unwrap();
    write(
        &wt.join("vendored-target/CACHEDIR.TAG"),
        crate::generated_artifact::build_tree::tests::SIG.as_bytes(),
    );
    let ok = crate::test_git_helpers::git_out(&wt, &["add", "vendored-target"])
        .status
        .success();
    assert!(ok);
    cargo_tree(&wt.join("vendored-target"));

    let report = reclaim_kept(
        tmp.path(),
        &class("issue", &open_issue),
        false,
        Duration::ZERO,
        &probes(&no_handles, &no_executables),
        &never_stop,
    );
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    let why = reasons(&report);
    assert!(why[".loom-target"].contains("symlinked"), "{why:?}");
    assert!(why["vendored-target"].contains("git tracks"), "{why:?}");
    assert!(outside.join("debug/deps/libx.rlib").exists(), "symlink target untouched");

    // A root owned by another uid is kept (simulated via the euid probe).
    let mut report = ReclaimReport::default();
    fs::remove_file(wt.join(".loom-target")).unwrap();
    cargo_tree(&wt.join(".loom-target"));
    let candidates = collect(
        tmp.path(),
        &class("issue", &open_issue),
        SystemTime::now(),
        Duration::ZERO,
        current_euid() + 1,
        &mut report,
    );
    assert!(candidates.is_empty(), "{candidates:?}");
    assert!(reasons(&report)[".loom-target"].contains("owned by uid"));
}

#[test]
#[serial]
fn open_handles_and_executing_binaries_keep_a_proven_root() {
    let held = |_: &Path| Some(true);
    let executing = |p: &Path| {
        vec![LiveExecutable {
            pid: 4242,
            exe: p.join("debug/x"),
        }]
    };
    for (open, exec, want) in [
        (
            &held as &dyn Fn(&Path) -> Option<bool>,
            &no_executables as &dyn Fn(&Path) -> Vec<LiveExecutable>,
            "open",
        ),
        (&no_handles, &executing, "4242"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = managed_worktree(tmp.path(), "pr-11");
        cargo_tree(&wt.join(".loom/target-doctor-11"));
        let report = reclaim_kept(
            tmp.path(),
            &class("pr", &open_pr),
            false,
            Duration::ZERO,
            &probes(open, exec),
            &never_stop,
        );
        assert!(report.removed.is_empty());
        assert!(wt.join(".loom/target-doctor-11/debug/x").exists());
        let why = &reasons(&report)[".loom/target-doctor-11"];
        assert!(why.contains(want), "{why}");
    }
}

#[test]
#[serial]
fn a_skipped_worktree_reports_its_discovered_roots_with_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = managed_worktree(tmp.path(), "issue-12");
    cargo_tree(&wt.join(".loom-target"));
    let busy = |_: &Path, _: u32| WorktreeDecision::SkipInUse("busy".to_string());
    let report = reclaim_kept(
        tmp.path(),
        &class("issue", &busy),
        false,
        Duration::ZERO,
        &probes(&no_handles, &no_executables),
        &never_stop,
    );
    assert!(wt.join(".loom-target").exists());
    let (artifact, why) = &report.kept[0];
    assert_eq!((artifact.name.as_str(), why.as_str()), (".loom-target", "busy"));
    assert!(artifact.bytes > 0);
}

// ----------------------------------------------------------------------------
// #17688: a build folder another repository owns, or one holding a repository
// ----------------------------------------------------------------------------

/// A build folder `target` inside a repository of its own at `wt/<owner>`:
/// the folder passes `prove_build_tree`, and the file that repository tracks
/// under it is edited on disk. Returns the edited file and its bytes, which a
/// pass must leave alone.
fn build_folder_of_another_repository(wt: &Path, owner: &str) -> (PathBuf, Vec<u8>) {
    let repo = wt.join(owner);
    seeded_repo(&repo);
    let folder = repo.join("target");
    cargo_tree(&folder);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "build output"]);
    let edit = b"edited by hand\n";
    let edited = folder.join("debug/deps/libx.rlib");
    write(&edited, edit);
    (edited, edit.to_vec())
}

/// Make the repository at `wt/<name>` a submodule checkout of the worktree:
/// its Git directory moves under the worktree's `.git/modules/`, a `.git`
/// file points there, and the worktree's index lists `name` as a gitlink.
fn make_submodule(wt: &Path, name: &str) {
    let repo = wt.join(name);
    let rev = git(&repo, &["rev-parse", "HEAD"]);
    fs::create_dir_all(wt.join(".git/modules")).unwrap();
    fs::rename(repo.join(".git"), wt.join(".git/modules").join(name)).unwrap();
    write(&repo.join(".git"), format!("gitdir: ../.git/modules/{name}\n").as_bytes());
    git(
        wt,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{rev},{name}"),
        ],
    );
}

/// A repository with one commit at `dir` and an uncommitted edit to a
/// tracked file beside it: work that exists nowhere else. Returns the commit
/// it must still resolve to.
fn plant_checkout(dir: &Path) -> String {
    seeded_repo(dir);
    write(&dir.join("tracked.txt"), b"uncommitted edit\n");
    git(dir, &["rev-parse", "HEAD"])
}

fn assert_work_survives(checkout: &Path, rev: &str, case: &str) {
    assert_eq!(
        fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
        "uncommitted edit\n",
        "{case}"
    );
    assert_eq!(git(checkout, &["rev-parse", "HEAD"]), rev, "{case}");
    // The helper trims Git's output, so the status column loses its leading space.
    assert_eq!(
        git(checkout, &["status", "--porcelain", "--untracked-files=no"]),
        "M tracked.txt",
        "{case}"
    );
}

fn reclaim(root: &Path, dry_run: bool) -> ReclaimReport {
    reclaim_kept(
        root,
        &class("issue", &open_issue),
        dry_run,
        Duration::ZERO,
        &probes(&no_handles, &no_executables),
        &never_stop,
    )
}

/// The worktree's index says nothing about a submodule's `target/`, so every
/// gate passed the folder and the edit went with it: once with the
/// submodule's gitfile present, once with it deleted, which leaves Git
/// resolving the checkout to the worktree again. The worktree's own build
/// folder beside it shows what still goes. Two real passes each.
#[test]
#[serial]
fn a_submodules_build_folder_survives_with_its_edited_file() {
    for (checkout, needle) in [
        (
            "present",
            "belongs to the repository at vendor, not the worktree: the worktree's index says nothing about its files",
        ),
        (
            "deleted",
            "cannot determine which repository owns it (vendor is a submodule in the worktree's index (mode 160000) but has no checkout here)",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = managed_worktree(tmp.path(), "issue-13");
        let (edited, bytes) = build_folder_of_another_repository(&wt, "vendor");
        make_submodule(&wt, "vendor");
        if checkout == "deleted" {
            fs::remove_file(wt.join("vendor/.git")).unwrap();
        }
        // What the reaper went by: the worktree lists nothing under the folder.
        assert_eq!(git(&wt, &["ls-files", "--", "vendor/target"]), "");
        cargo_tree(&wt.join(".loom-target"));

        for pass in 0..2 {
            let report = reclaim(tmp.path(), false);
            let case = format!("gitfile {checkout}, pass {pass}: {report:?}");
            assert_eq!(fs::read(&edited).unwrap(), bytes, "{case}");
            assert!(wt.join("vendor/tracked.txt").is_file(), "{case}");
            let gone = if pass == 0 {
                vec![(13, vec![".loom-target".to_string()])]
            } else {
                Vec::new()
            };
            assert_eq!(report.reclaimed, gone, "{case}");
            assert!(report.failed.is_empty() && report.skipped.is_empty(), "{case}");
            assert!(reasons(&report)["vendor/target"].contains(needle), "{case}");
        }
        assert!(!wt.join(".loom-target").exists(), "gitfile {checkout}");
    }
}

/// #17688: the same for an ordinary clone inside the worktree, which the
/// worktree's index never lists at all.
#[test]
#[serial]
fn an_ordinary_clones_build_folder_survives_with_its_edited_file() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = managed_worktree(tmp.path(), "issue-14");
    let (edited, bytes) = build_folder_of_another_repository(&wt, "other");
    assert_eq!(git(&wt, &["ls-files", "--", "other/target"]), "");

    for pass in 0..2 {
        let report = reclaim(tmp.path(), false);
        let case = format!("pass {pass}: {report:?}");
        assert_eq!(fs::read(&edited).unwrap(), bytes, "{case}");
        assert!(wt.join("other/tracked.txt").is_file(), "{case}");
        assert!(report.removed.is_empty() && report.failed.is_empty(), "{case}");
        assert!(
            reasons(&report)["other/target"]
                .contains("belongs to the repository at other, not the worktree"),
            "{case}"
        );
    }
}

/// #17688: an owner that cannot be determined, or a Git that cannot answer,
/// keeps the folder, and the reason says which of the two it was.
#[test]
#[serial]
fn a_build_folder_whose_owner_cannot_be_determined_is_kept() {
    // A gitfile that points nowhere: Git cannot say who owns the checkout.
    // Its sentence after `fatal:` differs between Git versions, so the
    // assertion stops before it.
    let tmp = tempfile::tempdir().unwrap();
    let wt = managed_worktree(tmp.path(), "issue-15");
    let (edited, bytes) = build_folder_of_another_repository(&wt, "vendor");
    make_submodule(&wt, "vendor");
    write(&wt.join("vendor/.git"), b"gitdir: /nonexistent/gitdir\n");
    let report = reclaim(tmp.path(), false);
    assert_eq!(fs::read(&edited).unwrap(), bytes, "{report:?}");
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(
        reasons(&report)["vendor/target"].contains(
            "cannot determine which repository owns it (git cannot say which repository owns vendor: fatal:"
        ),
        "{report:?}"
    );

    // Git failing on the worktree's index, for a folder the worktree owns.
    let tmp = tempfile::tempdir().unwrap();
    let wt = managed_worktree(tmp.path(), "issue-16");
    cargo_tree(&wt.join("src/target"));
    let index = fs::read(wt.join(".git/index")).unwrap();
    fs::write(wt.join(".git/index"), b"invalid index").unwrap();
    let report = reclaim(tmp.path(), false);
    fs::write(wt.join(".git/index"), &index).unwrap();
    assert!(wt.join("src/target/CACHEDIR.TAG").is_file(), "{report:?}");
    assert!(
        reasons(&report)["src/target"].contains(
            "cannot determine which repository owns it (git cannot say whether a submodule lies on the way to src/target: fatal:"
        ),
        "{report:?}"
    );
    // Git answering again: the folder is the worktree's own and goes.
    let report = reclaim(tmp.path(), false);
    assert_eq!(report.reclaimed, vec![(16, vec!["src/target".to_string()])], "{report:?}");
    assert!(!wt.join("src/target").exists());
}

/// #17688: a custom-named build folder holding a repository of its own is
/// kept, naming it, when the pass finds it and when it appears between the
/// two phases. The recheck just before removal is what catches the latter.
#[test]
#[serial]
fn a_custom_named_build_folder_holding_a_repository_is_kept_in_both_phases() {
    let kept = "holds a nested Git repository at .loom-target/tmp/work (`.git` directory): its work may exist nowhere else";
    for dry_run in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = managed_worktree(tmp.path(), "issue-17");
        let folder = wt.join(".loom-target");
        cargo_tree(&folder);
        let checkout = folder.join("tmp/work");
        let rev = plant_checkout(&checkout);

        let report = reclaim(tmp.path(), dry_run);
        let case = format!("found by the pass, dry_run={dry_run}: {report:?}");
        assert!(reasons(&report)[".loom-target"].contains(kept), "{case}");
        assert!(report.removed.is_empty() && report.failed.is_empty(), "{case}");
        assert_work_survives(&checkout, &rev, &case);

        // A candidate collected while the folder held nothing but cargo output.
        fs::remove_dir_all(folder.join("tmp")).unwrap();
        let mut collected = ReclaimReport::default();
        let candidates = collect(
            tmp.path(),
            &class("issue", &open_issue),
            SystemTime::now(),
            Duration::ZERO,
            current_euid(),
            &mut collected,
        );
        let names: Vec<_> = candidates.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, [".loom-target"], "{collected:?}");
        let rev = plant_checkout(&checkout);
        let mut report = ReclaimReport::default();
        remove(
            candidates,
            dry_run,
            &probes(&no_handles, &no_executables),
            &never_stop,
            &mut report,
        );
        let case = format!("appeared after collection, dry_run={dry_run}: {report:?}");
        assert!(reasons(&report)[".loom-target"].contains(kept), "{case}");
        assert!(report.removed.is_empty() && report.failed.is_empty(), "{case}");
        assert_work_survives(&checkout, &rev, &case);
    }
}

// ----------------------------------------------------------------------------
// The `pr-<N>` removal classifier, with the production `uncommitted` and
// `is_managed` probes and every other gate scripted.
// ----------------------------------------------------------------------------

struct Gates {
    procs: Vec<u32>,
    editables: Vec<String>,
    in_use: bool,
    status: PrStatus,
}

fn merged(minutes_ago: i64) -> PrStatus {
    PrStatus::Merged {
        merged_at: (Utc::now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339(),
    }
}

impl Default for Gates {
    fn default() -> Self {
        Self {
            procs: Vec::new(),
            editables: Vec::new(),
            in_use: false,
            status: merged(60),
        }
    }
}

fn decide(wt: &Path, gates: &Gates) -> WorktreeDecision {
    let opts = crate::worktree_reaper::reaper_clean_options(600);
    let in_use = |_: &Path| gates.in_use.then(InUseMarker::default);
    let procs = |_: &Path| gates.procs.clone();
    let editables = |_: &Path| gates.editables.clone();
    let status = |_: u32| gates.status.clone();
    let reachable = |_: &Path| true;
    let probes = PrWorktreeProbes {
        in_use_marker: &in_use,
        processes_using: &procs,
        editable_installs: &editables,
        ..production_pr_probes(&status, &reachable, Utc::now())
    };
    classify_pr_worktree(wt, 8, &opts, &probes)
}

#[test]
fn the_pr_classifier_removes_a_merged_worktree_holding_only_proven_build_output() {
    type Setup = fn(&Path);
    let none: Setup = |_| {};
    let cases: Vec<(&str, Setup, Gates, WorktreeDecision)> = vec![
        ("only a proven build tree", none, Gates::default(), WorktreeDecision::Remove),
        (
            "no .loom-managed",
            |wt| fs::remove_file(wt.join(".loom-managed")).unwrap(),
            Gates::default(),
            WorktreeDecision::SkipUnmanaged,
        ),
        (
            "active process",
            none,
            Gates {
                procs: vec![42],
                ..Gates::default()
            },
            WorktreeDecision::SkipInUse(String::new()),
        ),
        (
            "editable install",
            none,
            Gates {
                editables: vec!["pkg".into()],
                ..Gates::default()
            },
            WorktreeDecision::SkipEditable(String::new()),
        ),
        (
            ".loom-in-use",
            none,
            Gates {
                in_use: true,
                ..Gates::default()
            },
            WorktreeDecision::SkipInUse(String::new()),
        ),
        (
            "tracked change",
            |wt| write(&wt.join("tracked.txt"), b"edited"),
            Gates::default(),
            WorktreeDecision::SkipUncommitted,
        ),
        (
            "ordinary untracked .rs",
            |wt| write(&wt.join("scratch.rs"), b"fn f() {}"),
            Gates::default(),
            WorktreeDecision::SkipUncommitted,
        ),
        (
            "tagged dir with user source",
            |wt| mixed_tree(&wt.join(".loom-target")),
            Gates::default(),
            WorktreeDecision::SkipUncommitted,
        ),
        (
            "truncated signature",
            |wt| {
                write(&wt.join("t/CACHEDIR.TAG"), b"Signature: 8a47");
                write(&wt.join("t/debug/x.d"), b"d");
            },
            Gates::default(),
            WorktreeDecision::SkipUncommitted,
        ),
        (
            "PR open",
            none,
            Gates {
                status: PrStatus::Open,
                ..Gates::default()
            },
            WorktreeDecision::SkipPrOpen,
        ),
        (
            "within grace",
            none,
            Gates {
                status: merged(1),
                ..Gates::default()
            },
            WorktreeDecision::SkipGrace(0),
        ),
        (
            "PR status unknown",
            none,
            Gates {
                status: PrStatus::Unknown,
                ..Gates::default()
            },
            WorktreeDecision::SkipUnknownPrStatus,
        ),
        (
            "no PR",
            none,
            Gates {
                status: PrStatus::NoPr,
                ..Gates::default()
            },
            WorktreeDecision::SkipNotMerged(String::new()),
        ),
    ];
    for (name, setup, gates, want) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        seeded_repo(wt);
        write(&wt.join(".loom-managed"), b"");
        cargo_tree(&wt.join(".loom/target-doctor-1"));
        setup(wt);
        let got = decide(wt, &gates);
        assert_eq!(std::mem::discriminant(&got), std::mem::discriminant(&want), "{name}: {got:?}");
    }
}

fn check_reportable_notes(
    class: &WorktreeClass<'_>,
    below_floor: bool,
    folder: &str,
    unrelated: bool,
) {
    use crate::test_git_helpers::{commit_file, run as git};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let wt = managed_worktree(&root, &format!("{}-8", class.prefix));
    git(&wt, &["config", "core.excludesFile", "/dev/null"]);
    let caches: &[&str] = if folder == "target" {
        &["node_modules"]
    } else {
        &["node_modules", "target"]
    };
    let mut ignore = String::from("/.loom-managed\n");
    for cache in caches {
        ignore.push_str(&format!("/{cache}/\n"));
    }
    commit_file(&wt, ".gitignore", &ignore, "ignore generated output");
    for cache in caches {
        write(&wt.join(cache).join("output"), b"generated");
    }
    let notes = wt.join(folder).join("notes.md");
    write(&notes, b"unfinished notes\n");
    if unrelated {
        write(&wt.join("other.txt"), b"other work");
    } else {
        assert_eq!(git(&wt, &["status", "--porcelain", "-uall"]), format!("?? {folder}/notes.md"));
    }

    // For a past-grace merged PR the notes alone must keep the entire worktree.
    let probes = probes(&no_handles, &no_executables);
    for (pass, dry_run) in [false, false, true].into_iter().enumerate() {
        if class.prefix == "pr" {
            assert_eq!((class.classify)(&wt, 8), WorktreeDecision::SkipUncommitted);
        }
        let report = if below_floor {
            reclaim_idle_targets(std::slice::from_ref(&root), dry_run, &probes, &never_stop)
        } else {
            reclaim_kept(&root, class, dry_run, Duration::ZERO, &probes, &never_stop)
        };
        assert_eq!(fs::read(&notes).unwrap(), b"unfinished notes\n", "{report:?}");
        assert!(reasons(&report)[folder].contains("untracked"), "{report:?}");
        let expected = if pass == 0 { caches } else { &[] };
        let removed: Vec<_> = report.removed.iter().map(|a| a.name.as_str()).collect();
        let reclaimed: Vec<_> = report
            .reclaimed
            .iter()
            .flat_map(|(_, names)| names)
            .collect();
        assert_eq!(removed, expected, "{report:?}");
        assert_eq!(reclaimed, expected, "{report:?}");
        assert!(caches.iter().all(|cache| !wt.join(cache).exists()));
    }
}

#[test]
#[serial]
fn reportable_notes_survive_scheduled_and_below_floor_reclaim() {
    use crate::env_test_support::EnvGuard;
    use crate::worktree_activity::ACTIVITY_WINDOW_ENV;

    let _env = EnvGuard::set(ACTIVITY_WINDOW_ENV, "0").and_set("LOOM_WORKTREE_ROOT", None);
    let merged = |wt: &Path, _: u32| decide(wt, &Gates::default());
    for class in [class("issue", &open_issue), class("pr", &merged)] {
        for below_floor in [false, true] {
            check_reportable_notes(&class, below_floor, "coverage", false);
            check_reportable_notes(&class, below_floor, "coverage", true);
            check_reportable_notes(&class, below_floor, "target", false);
        }
    }
}

// ----------------------------------------------------------------------------
// #17652: a file no cargo record accounts for survives the host pass
// ----------------------------------------------------------------------------

/// Each file a person might save into a cargo target root, in a tree of its
/// own that would go whole without it: it stays byte for byte, cargo's files
/// around it go, and a second pass has nothing left to take. In either
/// layout a cargo writes (#17762).
#[test]
#[serial]
fn a_saved_file_survives_the_host_pass_while_cargos_files_go() {
    for layout in Layout::ALL {
        for (name, saved) in layout.handwritten() {
            let name = format!("{}: {name}", layout.name());
            let tmp = tempfile::tempdir().unwrap();
            let wt = managed_worktree(tmp.path(), "issue-18");
            let folder = wt.join(".loom-target");
            layout.tree(&folder);
            let file = saved(&folder);
            let note = fs::read(folder.join(&file)).unwrap();
            assert!(
                git(&wt, &["status", "--porcelain", "-uall", "--", ".loom-target"])
                    .contains(&file.display().to_string()),
                "{name}: not ignored"
            );

            let report = reclaim(tmp.path(), false);
            let case = format!("{name}: {report:?}");
            assert_eq!(fs::read(folder.join(&file)).unwrap(), note, "{case}");
            assert!(!folder.join(layout.library()).exists(), "{case}: cargo's library is freed");
            assert!(!folder.join("CACHEDIR.TAG").exists(), "{case}");
            assert!(
                reasons(&report)[".loom-target"].contains("cargo's records do not account for"),
                "{case}"
            );
            assert!(report.failed.is_empty() && report.skipped.is_empty(), "{case}");
            let removed: Vec<&str> = report.removed.iter().map(|a| a.name.as_str()).collect();
            assert_eq!(removed, [".loom-target"], "{case}");

            let again = reclaim(tmp.path(), false);
            assert!(again.removed.is_empty() && again.failed.is_empty(), "{name}: {again:?}");
            assert_eq!(fs::read(folder.join(&file)).unwrap(), note, "{name}");
        }
    }
}

/// The `pr-<N>` classifier's share: for a past-grace merged PR, each saved
/// file on its own keeps the worktree, in either layout.
#[test]
fn the_pr_classifier_keeps_a_worktree_for_a_file_saved_into_a_proven_tree() {
    for layout in Layout::ALL {
        for (name, saved) in layout.handwritten() {
            let tmp = tempfile::tempdir().unwrap();
            let wt = tmp.path();
            seeded_repo(wt);
            write(&wt.join(".loom-managed"), b"");
            let folder = wt.join(".loom/target-doctor-1");
            layout.tree(&folder);
            saved(&folder);
            let decision = decide(wt, &Gates::default());
            assert_eq!(decision, WorktreeDecision::SkipUncommitted, "{}: {name}", layout.name());
        }
    }
}

/// A tree cargo built whole but whose build script and rustdoc left files no
/// record lists: the library is freed, those stay, and the report says so
/// with the bytes of each half. In either layout, by the records that layout
/// keeps.
#[test]
#[serial]
fn cargo_output_no_record_lists_stays_while_the_rest_of_the_tree_is_freed() {
    for layout in Layout::ALL {
        for dry_run in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let wt = managed_worktree(tmp.path(), "issue-19");
            let folder = wt.join(".loom-target");
            layout.tree(&folder);
            rustdoc_output(&folder);
            build_script_output(&folder, layout);
            let ownership = build_tree::cargo_owned(&folder).unwrap();
            let total = tree_size_bytes(&folder);

            let report = reclaim(tmp.path(), dry_run);
            let case = format!("{} dry_run={dry_run}: {report:?}", layout.name());
            assert_eq!(report.reclaimed, [(19, vec![".loom-target".to_string()])], "{case}");
            assert!(report.failed.is_empty(), "{case}");
            let [removed] = &report.removed[..] else {
                panic!("{case}")
            };
            assert_eq!(removed.bytes, ownership.cargo_bytes(), "{case}");
            assert_eq!(report.bytes_kept(), total - ownership.cargo_bytes(), "{case}");
            assert!(reasons(&report)[".loom-target"].contains("2 other file(s)"), "{case}");
            for kept in [
                layout.script_output(&folder),
                folder.join("doc/x/index.html"),
                folder.join("debug/incremental"),
            ] {
                assert!(kept.exists(), "{case}: {}", kept.display());
            }
            for gone in layout.freed() {
                assert_eq!(folder.join(gone).exists(), dry_run, "{case}: {gone}");
            }
        }
    }
}

/// The first file below `dir`, at any depth, that `is_one` names.
fn first_file_below(dir: &Path, is_one: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).ok()?.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if is_one(&path) {
                return Some(path);
            }
        }
    }
    None
}

/// The first file below a target root's `debug/` that `is_one` names,
/// wherever its layout put it.
fn in_debug(folder: &Path, is_one: &dyn Fn(&Path) -> bool) -> PathBuf {
    first_file_below(&folder.join("debug"), is_one).unwrap()
}

/// The library a target root's `debug/` holds: in `deps/` of the pinned
/// layout, in a unit's `out/` of cargo 1.100's.
fn library_of(folder: &Path) -> PathBuf {
    in_debug(folder, &|path| path.extension().is_some_and(|ext| ext == "rlib"))
}

/// The build script's `OUT_DIR` of a target root: the directory holding the
/// file the script wrote.
fn out_dir_of(folder: &Path) -> PathBuf {
    in_debug(folder, &|path| path.file_name().is_some_and(|name| name == "generated.rs"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// The directory holding a build script's run record in a target root.
fn run_record_of(folder: &Path) -> PathBuf {
    in_debug(folder, &|path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("run-build-script-"))
            && path.extension().is_some_and(|ext| ext == "json")
    })
}

/// The directory holding a build script's run records in a target root:
/// `build/<unit>/` of the pinned layout, a unit's `run/` in cargo 1.100's.
fn run_dir_of(folder: &Path) -> PathBuf {
    in_debug(folder, &|path| path.file_name().is_some_and(|name| name == "root-output"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// #17652, on trees the real cargo built, in whichever layout the toolchain
/// writes (#17762). The control and every tree with a saved file are built
/// by the same commands, so no file is kept for a difference between the
/// trees.
#[test]
#[serial]
fn real_cargo_trees_keep_a_saved_file_and_free_cargos_output() {
    fn build(root: &Path, toolchain: Toolchain) -> (PathBuf, PathBuf, Layout) {
        let wt = managed_worktree(root, "pr-8");
        let folder = wt.join(".loom-target");
        let layout = real_cargo_tree(&folder, toolchain).unwrap();
        (wt, folder, layout)
    }
    let merged = |wt: &Path, _: u32| decide(wt, &Gates::default());
    let pass = |root: &Path| {
        reclaim_kept(
            root,
            &class("pr", &merged),
            false,
            Duration::ZERO,
            &probes(&no_handles, &no_executables),
            &never_stop,
        )
    };

    for toolchain in real_toolchains() {
        // The control: nothing saved in it. Cargo's records account for
        // every file but the output no record lists, and that alone keeps
        // the classifier out; with it gone, the records carry the whole tree.
        // The build script's `OUT_DIR` goes by name, not `debug/build` with
        // it: in cargo 1.100's layout that is where the records are.
        let tmp = tempfile::tempdir().unwrap();
        let (wt, folder, layout) = build(tmp.path(), toolchain);
        let said = format!("{} ({layout:?})", toolchain.name());
        let rlib = library_of(&folder);
        let out_dir = out_dir_of(&folder);
        let generated = first_file_below(&out_dir, &|_| true).unwrap();
        assert!(rlib.is_file() && generated.is_file(), "{said}");
        for dir in ["doc", "tmp", "debug/examples", "debug/incremental"] {
            assert!(folder.join(dir).is_dir(), "{said}: {dir}");
        }
        assert!(
            git(&wt, &["status", "--porcelain", "-uall", "--", ".loom-target"])
                .contains(".loom-target"),
            "{said}: not ignored"
        );
        assert_eq!(merged(&wt, 8), WorktreeDecision::SkipUncommitted, "{said}");
        assert!(
            !build_tree::cargo_owned(&folder)
                .unwrap()
                .everything_is_cargo(),
            "{said}"
        );
        for dir in ["doc", "tmp", "debug/incremental"] {
            fs::remove_dir_all(folder.join(dir)).unwrap();
        }
        fs::remove_dir_all(&out_dir).unwrap();
        assert_eq!(
            merged(&wt, 8),
            WorktreeDecision::Remove,
            "{said}: real records account for the rest"
        );

        // The control again, as built, through the host pass: the library is
        // freed, the script's own file and rustdoc's stay.
        let tmp = tempfile::tempdir().unwrap();
        let (wt, folder, _) = build(tmp.path(), toolchain);
        let rlib = library_of(&folder);
        let generated = first_file_below(&out_dir_of(&folder), &|_| true).unwrap();
        let report = pass(tmp.path());
        assert!(report.failed.is_empty() && report.skipped.is_empty(), "{said}: {report:?}");
        assert_eq!(report.reclaimed, [(8, vec![".loom-target".to_string()])], "{said}: {report:?}");
        assert!(!rlib.exists(), "{said}: the .rlib is freed");
        assert!(generated.is_file(), "{said}: the script's OUT_DIR file stays");
        assert!(wt.join(".loom-target/doc").is_dir(), "{said}");
        assert!(
            reasons(&report)[".loom-target"].contains("cargo's records do not account for"),
            "{said}: {report:?}"
        );

        fn save(folder: &Path, rel: &str) -> PathBuf {
            write(&folder.join(rel), b"handwritten note\n");
            PathBuf::from(rel)
        }
        fn out_note(folder: &Path) -> PathBuf {
            let notes = out_dir_of(folder).join("NOTES.md");
            save(folder, &notes.strip_prefix(folder).unwrap().display().to_string())
        }
        fn beside_run_record(folder: &Path) -> PathBuf {
            let notes = run_record_of(folder).with_file_name("NOTES.md");
            save(folder, &notes.strip_prefix(folder).unwrap().display().to_string())
        }
        fn in_run_dir(folder: &Path) -> PathBuf {
            let notes = run_dir_of(folder).join("NOTES.md");
            save(folder, &notes.strip_prefix(folder).unwrap().display().to_string())
        }
        let cases: [(&str, Saved); 10] = [
            ("doc/notes.md", |folder| save(folder, "doc/notes.md")),
            ("debug/calibration.a", |folder| save(folder, "debug/calibration.a")),
            ("debug/deps/NOTES.md", |folder| save(folder, "debug/deps/NOTES.md")),
            ("debug/build/<pkg>/out/NOTES.md", |folder| out_note(folder)),
            ("beside the run unit's record", |folder| beside_run_record(folder)),
            ("in the run records' directory", |folder| in_run_dir(folder)),
            ("debug/incremental/NOTES.md", |folder| {
                save(folder, "debug/incremental/NOTES.md")
            }),
            ("debug/examples/NOTES.md", |folder| save(folder, "debug/examples/NOTES.md")),
            ("tmp/NOTES.md", |folder| save(folder, "tmp/NOTES.md")),
            ("a fingerprint that is not one", |folder| {
                let json = run_record_of(folder).with_file_name("notes.json");
                write(&json, b"{}");
                PathBuf::from(json.strip_prefix(folder).unwrap())
            }),
        ];
        for (name, saved) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let (wt, folder, _) = build(tmp.path(), toolchain);
            let rlib = library_of(&folder);
            let file = saved(&folder);
            let note = fs::read(folder.join(&file)).unwrap();
            let case = format!("{said}: {name}");
            assert!(
                git(&wt, &["status", "--porcelain", "-uall", "--", ".loom-target"])
                    .contains(&file.display().to_string()),
                "{case}: not ignored"
            );
            assert_eq!(merged(&wt, 8), WorktreeDecision::SkipUncommitted, "{case}");

            let report = pass(tmp.path());
            let case = format!("{case}: {report:?}");
            assert_eq!(fs::read(folder.join(&file)).unwrap(), note, "{case}");
            assert!(!rlib.exists(), "{case}: the .rlib is freed");
            assert!(report.failed.is_empty() && report.skipped.is_empty(), "{case}");
            assert_eq!(merged(&wt, 8), WorktreeDecision::SkipUncommitted, "{case}: after the pass");
        }
    }
}

/// #17655, #17762: a root a real cargo built with nothing in it that no
/// record lists is cargo's whole, for the host triple and without one alike,
/// in either layout. The host pass takes it whole out of a kept worktree,
/// and it does not keep a merged `pr-<N>` worktree in place. Before #17655,
/// the proof rejected the lock file cargo takes in a profile and the cache
/// tag it writes into a triple directory; before #17762 it rejected every
/// profile cargo 1.100 built.
#[test]
#[serial]
fn real_cargo_trees_with_nothing_unlisted_go_whole() {
    let Some(triple) = host_triple() else {
        return;
    };
    let merged = |wt: &Path, _: u32| decide(wt, &Gates::default());
    // The host pass over a worktree kept for a reason of its own: an open PR.
    let pass = |root: &Path| {
        reclaim_kept(
            root,
            &class("pr", &open_pr),
            false,
            Duration::ZERO,
            &probes(&no_handles, &no_executables),
            &never_stop,
        )
    };
    for toolchain in real_toolchains() {
        for target in [None, Some(triple.as_str())] {
            let case = format!("{} --target {target:?}", toolchain.name());

            // Unignored, and still not user work: a merged PR's worktree that
            // holds it is removable.
            let tmp = tempfile::tempdir().unwrap();
            let wt = managed_worktree(tmp.path(), "pr-8");
            real_quiet_tree(&wt.join(".loom-target"), target, toolchain).unwrap();
            assert!(
                git(&wt, &["status", "--porcelain", "-uall", "--", ".loom-target"])
                    .contains(".loom-target"),
                "{case}: not ignored"
            );
            assert!(!build_tree::has_untracked_user_work(&wt), "{case}");
            assert_eq!(merged(&wt, 8), WorktreeDecision::Remove, "{case}");

            // Out of a kept worktree the host pass takes the whole root.
            let tmp = tempfile::tempdir().unwrap();
            let wt = managed_worktree(tmp.path(), "pr-8");
            let folder = wt.join(".loom-target");
            real_quiet_tree(&folder, target, toolchain).unwrap();
            let report = pass(tmp.path());
            assert!(report.failed.is_empty() && report.skipped.is_empty(), "{case}: {report:?}");
            assert!(report.kept.is_empty(), "{case}: {report:?}");
            assert_eq!(
                report.reclaimed,
                [(8, vec![".loom-target".to_string()])],
                "{case}: {report:?}"
            );
            assert!(!folder.exists(), "{case}: the whole root goes");

            // One file of a person's in the same kind of tree: the root is
            // kept whole with its reason, and a merged PR's worktree with it.
            let tmp = tempfile::tempdir().unwrap();
            let wt = managed_worktree(tmp.path(), "pr-8");
            let folder = wt.join(".loom-target");
            real_quiet_tree(&folder, target, toolchain).unwrap();
            let note = folder.join("debug/TODO");
            write(&note, b"handwritten note\n");
            assert_eq!(merged(&wt, 8), WorktreeDecision::SkipUncommitted, "{case}");
            let report = pass(tmp.path());
            assert!(report.failed.is_empty() && report.skipped.is_empty(), "{case}: {report:?}");
            assert!(
                reasons(&report)[".loom-target"].contains("not a proven cargo build tree"),
                "{case}: {report:?}"
            );
            assert_eq!(fs::read(&note).unwrap(), b"handwritten note\n", "{case}");
        }
    }
}
