//! #11193: agent-chosen cargo target dirs (`.loom-target/`,
//! `.loom/target-doctor-<N>/`, ...) in kept and merged worktrees.
//!
//! Two decisions are pinned separately: the `pr-<N>` removal classifier (a
//! proven build tree no longer counts as untracked user work, and every other
//! gate still holds), and the artifact-only reclaim (a proven, owned, idle,
//! contained, untracked root goes; anything else stays with a reason).
//! `#[serial]` because `enumerate_worktree_dirs` reads `LOOM_WORKTREE_ROOT`.

use super::*;
use crate::generated_artifact::build_tree::tests::{cargo_tree, mixed_tree, seeded_repo, write};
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
    assert!(outside.join("debug/deps/libx-1.rlib").exists(), "symlink target untouched");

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
    let edited = folder.join("debug/deps/libx-1.rlib");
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
