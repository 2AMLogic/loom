//! Tests for the kept-worktree artifact reclaim engine (#11071). Every fixture
//! lives in its own `tempfile` dir; no test scans `/tmp`, `$TMPDIR` or
//! `~/.cache` itself. `#[serial]` because `enumerate_worktree_dirs` reads the
//! process-wide `LOOM_WORKTREE_ROOT` and some tests set the activity-window
//! env var.

use super::*;
use crate::test_git_helpers::{commit_file, run as git};
use crate::worktree_activity::ACTIVITY_WINDOW_ENV;
use serial_test::serial;
use std::collections::BTreeMap;
use std::fs;

const MB: usize = 1024 * 1024;

fn no_handles(_: &Path) -> Option<bool> {
    Some(false)
}

fn held_open(_: &Path) -> Option<bool> {
    Some(true)
}

fn unprobeable(_: &Path) -> Option<bool> {
    None
}

fn no_executables(_: &Path) -> Vec<LiveExecutable> {
    Vec::new()
}

/// Every fixture on one volume unless a test injects otherwise.
fn one_volume(_: &Path) -> Option<u64> {
    Some(1)
}

fn free_probes() -> ArtifactProbes<'static> {
    ArtifactProbes {
        open_handles: &no_handles,
        executing_within: &no_executables,
        volume: &one_volume,
        euid: current_euid(),
    }
}

/// The 9243 shape: an open `loom:issue`, so the classifier keeps the
/// worktree but nothing marks it in use.
fn open_issue(_: &Path, _: u32) -> WorktreeDecision {
    WorktreeDecision::SkipIssueNotClosed("OPEN".to_string())
}

fn issue_class(classify: &dyn Fn(&Path, u32) -> WorktreeDecision) -> WorktreeClass<'_> {
    WorktreeClass {
        prefix: "issue",
        parse_name: &crate::worktree_ops::naming::issue_from_worktree,
        classify,
    }
}

/// A managed worktree with a source file and a committed-looking file.
fn worktree(root: &Path, name: &str) -> PathBuf {
    let wt = root.join(".loom/worktrees").join(name);
    fs::create_dir_all(wt.join("src")).unwrap();
    fs::write(wt.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    fs::write(wt.join("Cargo.lock"), "lock\n").unwrap();
    fs::write(wt.join(".loom-managed"), "").unwrap();
    git(&wt, &["init", "-q"]);
    git(&wt, &["config", "core.excludesFile", "/dev/null"]);
    // These fixtures model ordinary ignored build output.
    fs::write(
        wt.join(".gitignore"),
        "/target/\n/node_modules/\n/.venv/\n/.pytest_cache/\n/.ruff_cache/\n/.mypy_cache/\n/__pycache__/\n/coverage/\n",
    )
    .unwrap();
    wt.canonicalize().unwrap()
}

/// Put `bytes` of build output under `dir`.
fn fill(dir: &Path, bytes: usize) {
    fs::create_dir_all(dir.join("debug/deps")).unwrap();
    fs::write(dir.join("debug/deps/blob"), vec![7u8; bytes]).unwrap();
}

/// Every file outside the artifact dirs, with its content: the "source,
/// branch and uncommitted changes" a reclaim must never touch.
fn source_listing(wt: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![wt.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if dir == wt
                && [
                    "target",
                    "node_modules",
                    ".venv",
                    ".pytest_cache",
                    ".ruff_cache",
                    ".mypy_cache",
                    "__pycache__",
                ]
                .contains(&name.as_str())
            {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                out.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn run(root: &Path, classify: &dyn Fn(&Path, u32) -> WorktreeDecision) -> ReclaimReport {
    reclaim_kept(root, &issue_class(classify), false, Duration::ZERO, &free_probes(), &never_stop)
}

fn with_activity_window<T>(minutes: &str, body: impl FnOnce() -> T) -> T {
    let previous = std::env::var(ACTIVITY_WINDOW_ENV).ok();
    std::env::set_var(ACTIVITY_WINDOW_ENV, minutes);
    let out = body();
    match previous {
        Some(v) => std::env::set_var(ACTIVITY_WINDOW_ENV, v),
        None => std::env::remove_var(ACTIVITY_WINDOW_ENV),
    }
    out
}

#[test]
#[serial]
fn an_idle_kept_worktree_loses_its_target_and_keeps_its_source() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-9243");
    fill(&wt.join("target"), MB);
    fill(&wt.join("node_modules"), 1024);
    let before = source_listing(&wt);

    let report = run(tmp.path(), &open_issue);

    assert!(!wt.join("target").exists());
    assert!(!wt.join("node_modules").exists());
    assert_eq!(source_listing(&wt), before, "source and lockfile untouched");
    assert_eq!(report.scanned, 1);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!(report.reclaimed, vec![(9243, vec!["target".into(), "node_modules".into()])]);
    assert!(report.bytes_freed() >= MB as u64);
    assert!(report
        .removed
        .iter()
        .all(|a| a.class == "issue" && a.worktree == wt));
}

#[test]
#[serial]
fn a_worktree_the_classifier_holds_in_use_is_kept_with_its_bytes_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-7");
    fill(&wt.join("target"), MB);
    let in_use = |_: &Path, _: u32| {
        WorktreeDecision::SkipInUse("active process(es) using worktree: [42]".to_string())
    };

    let report = run(tmp.path(), &in_use);

    assert!(wt.join("target").is_dir());
    assert_eq!(report.skipped.len(), 1);
    assert!(report.skipped[0].1.contains("active process"));
    let (kept, why) = &report.kept[0];
    assert_eq!(kept.name, "target");
    assert!(kept.bytes >= MB as u64, "a skip reports the bytes it leaves");
    assert!(why.contains("active process"));
}

#[test]
#[serial]
fn a_live_claim_lock_keeps_the_worktree_on_the_below_floor_pass() {
    // The cross-root pass reads the local claim locks itself.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let wt = worktree(&root, "issue-5");
    fill(&wt.join("target"), MB);
    fs::create_dir_all(root.join(".loom/locks/issue-5")).unwrap();

    let report = with_activity_window("0", || {
        reclaim_idle_targets(std::slice::from_ref(&root), false, &free_probes(), &never_stop)
    });

    assert!(wt.join("target").is_dir());
    assert!(report.removed.is_empty());
    assert!(report.skipped[0].1.contains("claim-lock"), "{:?}", report.skipped);
}

#[test]
#[serial]
fn a_fresh_write_inside_the_activity_window_keeps_the_target() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-8");
    fill(&wt.join("target"), 1024);

    let report = reclaim_kept(
        tmp.path(),
        &issue_class(&open_issue),
        false,
        Duration::from_secs(30 * 60),
        &free_probes(),
        &never_stop,
    );

    assert!(wt.join("target").is_dir());
    assert!(report.skipped[0].1.contains("recent filesystem activity"));
    assert_eq!(report.kept.len(), 1);
}

#[test]
#[serial]
fn a_symlinked_target_is_kept_and_never_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-9");
    let shared = tmp.path().join("shared-cargo-target");
    fill(&shared, MB);
    std::os::unix::fs::symlink(&shared, wt.join("target")).unwrap();
    std::os::unix::fs::symlink(&shared, wt.join("node_modules")).unwrap();

    let report = run(tmp.path(), &open_issue);

    assert!(fs::symlink_metadata(wt.join("target"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(shared.join("debug/deps/blob").is_file(), "the link target is untouched");
    assert!(report.removed.is_empty());
    assert_eq!(report.kept.len(), 2);
    for (a, why) in &report.kept {
        assert!(why.contains("symlink"), "{why}");
        assert_eq!(a.bytes, 0, "a symlink is not measured through");
    }
}

#[test]
#[serial]
fn a_target_backing_a_live_executable_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-10");
    fill(&wt.join("target"), 1024);
    let exe = wt.join("target/debug/deps/blob");
    let running = move |_: &Path| {
        vec![LiveExecutable {
            pid: 4242,
            exe: exe.clone(),
        }]
    };
    let probes = ArtifactProbes {
        open_handles: &no_handles,
        executing_within: &running,
        volume: &one_volume,
        euid: current_euid(),
    };

    let report = reclaim_kept(
        tmp.path(),
        &issue_class(&open_issue),
        false,
        Duration::ZERO,
        &probes,
        &never_stop,
    );

    assert!(wt.join("target").is_dir());
    assert!(report.removed.is_empty());
    assert!(report.kept[0].1.contains("live process"), "{}", report.kept[0].1);
}

#[test]
#[serial]
fn an_open_handle_or_an_unprobeable_host_keeps_the_target() {
    for (probe, needle) in [
        (&held_open as &dyn Fn(&Path) -> Option<bool>, "holds a file open"),
        (&unprobeable as &dyn Fn(&Path) -> Option<bool>, "probe unavailable"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = worktree(tmp.path(), "issue-11");
        fill(&wt.join("target"), 1024);
        let probes = ArtifactProbes {
            open_handles: probe,
            executing_within: &no_executables,
            volume: &one_volume,
            euid: current_euid(),
        };
        let report = reclaim_kept(
            tmp.path(),
            &issue_class(&open_issue),
            false,
            Duration::ZERO,
            &probes,
            &never_stop,
        );
        assert!(wt.join("target").is_dir());
        assert!(report.kept[0].1.contains(needle), "{}", report.kept[0].1);
    }
}

#[test]
#[serial]
fn a_target_owned_by_another_uid_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-12");
    fill(&wt.join("target"), 1024);
    let probes = ArtifactProbes {
        euid: current_euid().wrapping_add(1),
        ..free_probes()
    };
    let report = reclaim_kept(
        tmp.path(),
        &issue_class(&open_issue),
        false,
        Duration::ZERO,
        &probes,
        &never_stop,
    );
    assert!(wt.join("target").is_dir());
    assert!(report.kept[0].1.contains("owned by uid"));
}

#[test]
#[serial]
fn removal_is_largest_first_and_stops_once_above_the_floor() {
    let tmp = tempfile::tempdir().unwrap();
    let small = worktree(tmp.path(), "issue-1");
    let big = worktree(tmp.path(), "issue-2");
    let mid = worktree(tmp.path(), "issue-3");
    fill(&small.join("target"), MB);
    fill(&big.join("target"), 3 * MB);
    fill(&mid.join("target"), 2 * MB);
    // "Free space" is back above the floor once the largest is gone.
    let big_target = big.join("target");
    let stop = |_: &ArtifactDir| {
        (!big_target.exists()).then(|| "free space back above the floor".to_string())
    };

    let report = reclaim_kept(
        tmp.path(),
        &issue_class(&open_issue),
        false,
        Duration::ZERO,
        &free_probes(),
        &stop,
    );

    assert!(!big.join("target").exists());
    assert!(mid.join("target").is_dir());
    assert!(small.join("target").is_dir());
    assert_eq!(report.reclaimed, vec![(2, vec!["target".to_string()])]);
    let deferred: Vec<u32> = report.deferred.iter().map(|(a, _)| a.num).collect();
    assert_eq!(deferred, vec![3, 1], "the rest wait, largest first");
    assert!(report
        .deferred
        .iter()
        .all(|(_, why)| why.contains("above the floor")));
    assert!(report
        .stopped
        .as_deref()
        .unwrap()
        .contains("above the floor"));
}

#[test]
#[serial]
fn the_scheduled_tier_never_stops_and_still_goes_largest_first() {
    let tmp = tempfile::tempdir().unwrap();
    for (name, size) in [("issue-1", MB), ("issue-2", 3 * MB), ("issue-3", 2 * MB)] {
        fill(&worktree(tmp.path(), name).join("target"), size);
    }
    let report = run(tmp.path(), &open_issue);
    let order: Vec<u32> = report.removed.iter().map(|a| a.num).collect();
    assert_eq!(order, vec![2, 3, 1]);
    assert!(report.deferred.is_empty() && report.stopped.is_none());
}

#[test]
#[serial]
fn a_dry_run_lists_without_removing() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-13");
    fill(&wt.join("target"), 1024);
    let report = reclaim_kept(
        tmp.path(),
        &issue_class(&open_issue),
        true,
        Duration::ZERO,
        &free_probes(),
        &never_stop,
    );
    assert!(report.dry_run);
    assert_eq!(report.removed.len(), 1);
    assert!(wt.join("target").is_dir());
}

#[test]
#[serial]
fn a_private_workspace_issue_is_skipped_with_a_reason_not_silently() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-14");
    fill(&wt.join("target"), 1024);
    fs::create_dir_all(tmp.path().join(".loom/private-jobs")).unwrap();
    fs::write(tmp.path().join(".loom/private-jobs/issue-14.json"), "{}").unwrap();
    let report = run(tmp.path(), &open_issue);
    assert!(wt.join("target").is_dir());
    assert!(report.skipped[0].1.contains("private-workspace"));
}

/// Set every mtime under `path` (post-order) `secs` into the past.
fn backdate(path: &Path, secs: u64) {
    let when = SystemTime::now() - Duration::from_secs(secs);
    let meta = fs::symlink_metadata(path).unwrap();
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path).unwrap().flatten() {
            backdate(&entry.path(), secs);
        }
    }
    let file = if meta.is_dir() {
        fs::File::open(path).unwrap()
    } else {
        fs::File::options().write(true).open(path).unwrap()
    };
    file.set_modified(when).unwrap();
}

fn reflog_entry(age_secs: u64) -> String {
    let at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - age_secs;
    format!(
        "{z} {z} A U Thor <a@example.com> {at} +0000\tcommit: work\n",
        z = "0".repeat(40)
    )
}

/// #11071 regression. `git gc` (`reflog expire --all`) rewrites every linked
/// worktree's `logs/HEAD` without adding an entry; on loom-worker-1 that
/// made all 84 kept worktrees read as live, so none was ever trimmed. A
/// worktree idle for hours whose reflog was just rewritten is trimmed, and
/// one whose reflog gained a real entry is not.
#[test]
#[serial]
fn a_gc_rewritten_reflog_no_longer_pins_an_idle_worktrees_target() {
    for (newest_entry_age, expect_trim) in [(10 * 3600, true), (60, false)] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = worktree(tmp.path(), "issue-9243");
        fill(&wt.join("target"), MB);
        // A real (relocated) git dir, so the tracked-files check can answer.
        let gitdir = tmp.path().join("gitdir/worktrees/issue-9243");
        fs::create_dir_all(gitdir.parent().unwrap()).unwrap();
        fs::rename(wt.join(".git"), &gitdir).unwrap();
        fs::create_dir_all(gitdir.join("logs")).unwrap();
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature/issue-9243\n").unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let read_tree = crate::test_git_helpers::git_out(&wt, &["read-tree", "--empty"]);
        assert!(read_tree.status.success());
        fs::write(gitdir.join("logs/HEAD"), reflog_entry(10 * 3600)).unwrap();
        backdate(tmp.path(), 2 * 3600);
        // The gc rewrite (or a real commit): fresh mtime on logs/HEAD.
        let mut log = reflog_entry(10 * 3600);
        if newest_entry_age < 3600 {
            log.push_str(&reflog_entry(newest_entry_age));
        }
        fs::write(gitdir.join("logs/HEAD"), log).unwrap();

        let report = reclaim_kept(
            tmp.path(),
            &issue_class(&open_issue),
            false,
            Duration::from_secs(30 * 60),
            &free_probes(),
            &never_stop,
        );

        assert_eq!(!wt.join("target").exists(), expect_trim, "{report:?}");
        if !expect_trim {
            assert!(report.skipped[0].1.contains("recent filesystem activity"));
        }
    }
}

#[test]
#[serial]
fn the_below_floor_pass_spans_every_root_largest_first() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let small = worktree(a.path(), "issue-1");
    let big = worktree(b.path(), "pr-2");
    let mid = worktree(b.path(), "issue-3");
    fill(&small.join("target"), MB);
    fill(&big.join("target"), 3 * MB);
    fill(&mid.join("target"), 2 * MB);
    let big_target = big.join("target");
    let stop = |_: &ArtifactDir| (!big_target.exists()).then(|| "above the floor".to_string());
    let roots = [a.path().to_path_buf(), b.path().to_path_buf()];

    let report =
        with_activity_window("0", || reclaim_idle_targets(&roots, false, &free_probes(), &stop));

    assert!(!big.join("target").exists(), "{report:?}");
    assert!(mid.join("target").is_dir() && small.join("target").is_dir());
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].class, "pr");
    assert_eq!(report.deferred.len(), 2);
    assert_eq!(report.scanned, 3);
}

/// #11129 review: candidates are sorted across roots, so the stop must be
/// judged per volume. Volume H (healthy, above the floor) holds the largest
/// cache; volume P (pressured, below it) holds the rest. Each volume's free
/// space is injected on its own. H's caches are never removed and never stop
/// P's reclaim; P is reclaimed until *its* free space is back above the floor.
#[test]
#[serial]
fn a_healthy_volume_neither_blocks_nor_loses_caches_to_a_pressured_one() {
    // `p_needs`: how many of P's targets must go before P is above the floor.
    for p_needs in [1usize, 2] {
        let h = tempfile::tempdir().unwrap();
        let p = tempfile::tempdir().unwrap();
        let h_root = h.path().canonicalize().unwrap();
        let p_root = p.path().canonicalize().unwrap();
        let h_big = worktree(&h_root, "issue-1");
        let h_small = worktree(&h_root, "pr-2");
        let p_big = worktree(&p_root, "issue-3");
        let p_small = worktree(&p_root, "issue-4");
        fill(&h_big.join("target"), 5 * MB);
        fill(&h_small.join("target"), MB);
        fill(&p_big.join("target"), 3 * MB);
        fill(&p_small.join("target"), 2 * MB);

        let volume = |wt: &Path| Some(if wt.starts_with(&h_root) { 10 } else { 20 });
        let probes = ArtifactProbes {
            volume: &volume,
            ..free_probes()
        };
        let h_asked = std::cell::Cell::new(0);
        let p_targets = [p_big.join("target"), p_small.join("target")];
        let stop = |a: &ArtifactDir| {
            if a.worktree.starts_with(&h_root) {
                h_asked.set(h_asked.get() + 1);
                return Some("free space back above the floor (H: 80G >= 20G)".to_string());
            }
            let gone = p_targets.iter().filter(|t| !t.exists()).count();
            (gone >= p_needs).then(|| "free space back above the floor (P)".to_string())
        };
        let roots = [h_root.clone(), p_root.clone()];

        let report =
            with_activity_window("0", || reclaim_idle_targets(&roots, false, &probes, &stop));

        assert!(h_big.join("target").is_dir(), "healthy volume kept: {report:?}");
        assert!(h_small.join("target").is_dir(), "healthy volume kept: {report:?}");
        assert_eq!(h_asked.get(), 1, "H is measured once, then deferred as a volume");
        assert!(!p_big.join("target").exists(), "pressured volume reclaimed: {report:?}");
        assert_eq!(!p_small.join("target").exists(), p_needs == 2, "{report:?}");
        let removed: Vec<u32> = report.removed.iter().map(|a| a.num).collect();
        assert_eq!(removed, if p_needs == 1 { vec![3] } else { vec![3, 4] });
        for (a, why) in &report.deferred {
            let on_h = a.worktree.starts_with(&h_root);
            assert_eq!(why.contains("(H:"), on_h, "{a:?} deferred with its own volume's reason");
        }
        let deferred: Vec<u32> = report.deferred.iter().map(|(a, _)| a.num).collect();
        assert_eq!(
            deferred,
            if p_needs == 1 {
                vec![1, 4, 2]
            } else {
                vec![1, 2]
            }
        );
    }
}

#[test]
fn log_report_handles_every_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = |num: u32, bytes: u64| ArtifactDir {
        class: "issue",
        num,
        worktree: tmp.path().join(format!("issue-{num}")),
        name: "target".to_string(),
        bytes,
    };
    log_report(tmp.path(), &ReclaimReport::default(), "issue");
    let full = ReclaimReport {
        scanned: 4,
        reclaimed: vec![(1, vec!["target".to_string()])],
        skipped: vec![(2, "in use".to_string())],
        removed: vec![dir(1, 10)],
        kept: vec![
            (dir(2, 5), "in use".to_string()),
            (dir(4, 0), "symlink".to_string()),
        ],
        deferred: vec![(dir(3, 1), "above the floor".to_string())],
        stopped: Some("above the floor".to_string()),
        failed: vec![(dir(5, 2), "EACCES".to_string())],
        dry_run: false,
    };
    log_idle_target_report(tmp.path(), &full);
    assert_eq!(full.bytes_freed(), 10);
    assert_eq!(full.bytes_kept(), 6);
    assert!(full.detail().contains("bytes_freed=10"));
}

#[test]
#[serial]
fn python_caches_and_venv_are_reclaimed_from_an_idle_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-31");
    let names = [
        ".pytest_cache",
        ".ruff_cache",
        ".mypy_cache",
        "__pycache__",
        ".venv",
    ];
    for n in names {
        fill(&wt.join(n), 1024);
    }
    let before = source_listing(&wt);

    let report = run(tmp.path(), &open_issue);

    for n in names {
        assert!(!wt.join(n).exists(), "{n} should be reclaimed");
    }
    assert_eq!(source_listing(&wt), before);
    assert!(report.kept.is_empty(), "{:?}", report.kept);
}

#[test]
#[serial]
fn a_tracked_artifact_directory_is_kept_with_a_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-32");
    fill(&wt.join(".venv"), 1024);
    fill(&wt.join(".pytest_cache"), 1024);
    let add = crate::test_git_helpers::git_out(&wt, &["add", "-f", ".venv/debug/deps/blob"]);
    assert!(add.status.success());

    let report = run(tmp.path(), &open_issue);

    assert!(wt.join(".venv/debug/deps/blob").is_file(), "tracked dir untouched");
    assert!(!wt.join(".pytest_cache").exists(), "untracked sibling reclaimed");
    let kept: Vec<_> = report
        .kept
        .iter()
        .filter(|(a, _)| a.name == ".venv")
        .collect();
    assert_eq!(kept.len(), 1, "{:?}", report.kept);
    assert!(kept[0].1.contains("tracks files"), "{}", kept[0].1);
}

#[test]
#[serial]
fn a_symlinked_python_cache_is_kept_and_never_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-33");
    let shared = tmp.path().join("shared-cache");
    fill(&shared, 1024);
    std::os::unix::fs::symlink(&shared, wt.join(".mypy_cache")).unwrap();

    let report = run(tmp.path(), &open_issue);

    assert!(shared.join("debug/deps/blob").is_file());
    assert!(report.removed.is_empty());
    assert_eq!(report.kept.len(), 1);
    assert!(report.kept[0].1.contains("symlink"), "{}", report.kept[0].1);
}

#[test]
#[serial]
fn an_open_handle_keeps_a_python_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-34");
    fill(&wt.join(".ruff_cache"), 1024);
    let probes = ArtifactProbes {
        open_handles: &held_open,
        executing_within: &no_executables,
        volume: &one_volume,
        euid: current_euid(),
    };
    let report = reclaim_kept(
        tmp.path(),
        &issue_class(&open_issue),
        false,
        Duration::ZERO,
        &probes,
        &never_stop,
    );
    assert!(wt.join(".ruff_cache").is_dir());
    assert!(report.kept[0].1.contains("holds a file open"), "{}", report.kept[0].1);
}

// ---------------------------------------------------------------------------
// #17654: a Git repository nested inside a fixed-name directory
// ---------------------------------------------------------------------------

/// The repository shapes the outer worktree's index reports nothing for.
#[derive(Clone, Copy, Debug)]
enum Nested {
    /// An ordinary checkout: `.git` is a directory.
    Checkout,
    /// A linked worktree of a repository outside the directory: `.git` is a file.
    LinkedWorktree,
    /// `git init --bare`: `HEAD` and `objects/`, and no `.git` at all.
    Bare,
}

const NESTED_FORMS: [(Nested, &str); 3] = [
    (Nested::Checkout, "(`.git` directory)"),
    (Nested::LinkedWorktree, "(`.git` file)"),
    (Nested::Bare, "(bare: `HEAD` and `objects`)"),
];

/// A repository with one commit at `dir`, which is outside every worktree.
fn outside_repo(dir: &Path) -> String {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    commit_file(dir, "work.txt", "committed\n", "seed")
}

/// Plant a repository of `form` at `at` holding work a removal would lose
/// (an uncommitted edit, or a bare repository's only copy of a branch), and
/// return the commit it must still resolve afterwards. `outside` is where the
/// forms that need a second repository put it.
fn plant(form: Nested, at: &Path, outside: &Path) -> String {
    let rev = match form {
        Nested::Checkout => {
            fs::create_dir_all(at).unwrap();
            git(at, &["init", "-q", "-b", "main"]);
            commit_file(at, "work.txt", "committed\n", "seed")
        }
        Nested::LinkedWorktree => {
            let rev = outside_repo(outside);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            git(outside, &["worktree", "add", "-q", "-b", "side", at.to_str().unwrap()]);
            rev
        }
        Nested::Bare => {
            let rev = outside_repo(outside);
            fs::create_dir_all(at).unwrap();
            git(at, &["init", "-q", "--bare", "-b", "main"]);
            git(outside, &["push", "-q", at.to_str().unwrap(), "main"]);
            return rev;
        }
    };
    fs::write(at.join("work.txt"), "uncommitted edit\n").unwrap();
    rev
}

/// What [`plant`] put at `at` is all still there and still a repository.
fn assert_work_survives(form: Nested, at: &Path, rev: &str, case: &str) {
    if matches!(form, Nested::Bare) {
        assert_eq!(git(at, &["rev-parse", "refs/heads/main"]), rev, "{case}");
        return;
    }
    assert_eq!(fs::read_to_string(at.join("work.txt")).unwrap(), "uncommitted edit\n", "{case}");
    assert_eq!(
        git(at, &["status", "--porcelain", "--untracked-files=no"]),
        "M work.txt",
        "{case}"
    );
    assert_eq!(git(at, &["rev-parse", "HEAD"]), rev, "{case}");
}

fn kept_reason<'r>(report: &'r ReclaimReport, name: &str) -> &'r str {
    let kept: Vec<_> = report.kept.iter().filter(|(a, _)| a.name == name).collect();
    assert_eq!(kept.len(), 1, "{name} is kept exactly once: {report:?}");
    &kept[0].1
}

#[test]
#[serial]
fn git_checks_the_directory_the_volume_resolves() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-53");
    let target = wt.join("target");
    commit_file(&wt, ".gitignore", "", "no ignored files");
    fs::create_dir(wt.join("Target")).unwrap();
    fs::write(wt.join("Target/notes.md"), b"draft").unwrap();
    if target.exists() {
        assert!(git_files_keep_reason(&wt, "target")
            .unwrap()
            .contains("untracked"));
    } else {
        // Two spellings on a case-sensitive volume can be unrelated directories.
        fs::create_dir(&target).unwrap();
        assert_eq!(git_files_keep_reason(&wt, "target"), None);
    }
}

#[test]
#[serial]
fn removal_rechecks_git_for_newly_reportable_files() {
    let _root = crate::env_test_support::EnvGuard::clear(&["LOOM_WORKTREE_ROOT"]);
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-52");
    commit_file(&wt, ".gitignore", "/coverage/\n", "ignore coverage");
    let notes = wt.join("coverage/notes.md");
    fs::create_dir(wt.join("coverage")).unwrap();
    fs::write(&notes, b"draft").unwrap();
    let mut report = ReclaimReport::default();
    let probes = free_probes();
    let candidates = collect(
        tmp.path(),
        &issue_class(&open_issue),
        SystemTime::now(),
        Duration::ZERO,
        probes.euid,
        &mut report,
    );
    assert_eq!(candidates.len(), 1, "{report:?}");

    // Only the ignore rule changes. The candidate's inode and ctime do not.
    fs::write(wt.join(".gitignore"), "").unwrap();
    for dry_run in [true, false] {
        let mut report = ReclaimReport::default();
        remove(candidates.clone(), dry_run, &probes, &never_stop, &mut report);
        assert!(kept_reason(&report, "coverage").contains("untracked"));
        assert!(report.removed.is_empty() && report.reclaimed.is_empty());
        assert_eq!(fs::read(&notes).unwrap(), b"draft");
    }

    fs::write(wt.join(".git/index"), b"invalid index").unwrap();
    let check_failure = |report: ReclaimReport| {
        assert!(kept_reason(&report, "coverage").contains("git cannot"));
        assert!(report.removed.is_empty() && report.reclaimed.is_empty());
        assert_eq!(fs::read(&notes).unwrap(), b"draft");
    };
    remove(candidates, false, &probes, &never_stop, &mut report);
    check_failure(report);
    check_failure(run(tmp.path(), &open_issue));
}

#[test]
#[serial]
fn a_cargo_root_inside_a_kept_directory_shares_its_keep_decision() {
    use crate::generated_artifact::build_tree::tests::cargo_tree;

    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-44");
    cargo_tree(&wt.join("target/cargo"));
    let checkout = wt.join("target/cargo/tmp/source");
    let rev = plant(Nested::Checkout, &checkout, tmp.path());
    cargo_tree(&wt.join("target-other"));

    for dry_run in [true, false] {
        let report = reclaim_kept(
            tmp.path(),
            &issue_class(&open_issue),
            dry_run,
            Duration::ZERO,
            &free_probes(),
            &never_stop,
        );
        assert_eq!(report.reclaimed, vec![(44, vec!["target-other".into()])], "{report:?}");
        assert!(kept_reason(&report, "target").contains("target/cargo/tmp/source"));
        assert!(report.failed.is_empty(), "{report:?}");
        assert_work_survives(Nested::Checkout, &checkout, &rev, "target/cargo/tmp/source");
        assert_eq!(wt.join("target-other").exists(), dry_run);
    }
}

#[test]
#[serial]
fn replacing_a_fixed_directory_during_discovery_keeps_its_new_cargo_child() {
    use crate::generated_artifact::build_tree::tests::cargo_tree;

    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-48");
    let target = wt.join("target");
    let replacement = tmp.path().join("replacement");
    let previous = tmp.path().join("previous");
    let checkout = Path::new("cargo/tmp/source");
    for generation in [&target, &replacement] {
        cargo_tree(&generation.join("cargo"));
    }
    let old_rev = plant(Nested::Checkout, &target.join(checkout), tmp.path());
    let new_rev = plant(Nested::Checkout, &replacement.join(checkout), tmp.path());
    fill(&wt.join("node_modules"), 1024);

    let probes = free_probes();
    let mut collected = ReclaimReport::default();
    let candidates = collect_with_discovery(
        tmp.path(),
        &issue_class(&open_issue),
        SystemTime::now(),
        Duration::ZERO,
        probes.euid,
        &mut collected,
        &|worktree| {
            fs::rename(&target, &previous).unwrap();
            fs::rename(&replacement, &target).unwrap();
            build_tree::discover_build_roots(worktree)
        },
    );
    assert!(kept_reason(&collected, "target").contains("target/cargo/tmp/source"));
    assert_eq!(
        candidates
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["node_modules"]
    );
    for dry_run in [true, false] {
        let mut report = collected.clone();
        remove(candidates.clone(), dry_run, &probes, &never_stop, &mut report);
        assert_eq!(report.reclaimed, vec![(48, vec!["node_modules".into()])], "{report:?}");
        assert_work_survives(Nested::Checkout, &target.join(checkout), &new_rev, "replacement");
        assert_work_survives(Nested::Checkout, &previous.join(checkout), &old_rev, "previous");
        assert_eq!(wt.join("node_modules").exists(), dry_run);
    }
}

/// Git can keep its object store outside a bare repository while its
/// worktree-private refs still live in the directory being reclaimed.
#[test]
#[serial]
fn reclaim_keeps_a_bare_repository_with_an_external_common_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-50");
    let common = tmp.path().join("common.git");
    git(tmp.path(), &["init", "--bare", "-q", common.to_str().unwrap()]);
    let bare = wt.join("target/build.git");
    fs::create_dir_all(&bare).unwrap();
    fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(bare.join("commondir"), common.to_str().unwrap()).unwrap();
    assert_eq!(git(&bare, &["rev-parse", "--is-bare-repository"]), "true");
    let tree = git(&bare, &["mktree"]);
    let rev = git(&bare, &["commit-tree", &tree, "-m", "private commit"]);
    let private_ref = "refs/worktree/only-here";
    git(&bare, &["update-ref", private_ref, &rev]);
    assert!(bare.join(private_ref).is_file());
    assert!(git(&common, &["for-each-ref"]).is_empty());
    fill(&wt.join("coverage"), 1024);

    for dry_run in [true, false] {
        let report = reclaim_kept(
            tmp.path(),
            &issue_class(&open_issue),
            dry_run,
            Duration::ZERO,
            &free_probes(),
            &never_stop,
        );
        assert_eq!(report.reclaimed, vec![(50, vec!["coverage".into()])], "{report:?}");
        assert!(kept_reason(&report, "target").contains("target/build.git"));
        assert_eq!(git(&bare, &["rev-parse", "--verify", private_ref]), rev);
        assert_eq!(wt.join("coverage").exists(), dry_run);
    }
}

#[test]
#[serial]
fn reclaim_keeps_a_fixed_directory_replaced_or_lost_during_the_probes() {
    for dry_run in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = worktree(tmp.path(), "issue-51");
        for name in ["target", ".venv", "coverage"] {
            fill(&wt.join(name), 1024);
        }
        let replacement = tmp.path().join("replacement");
        let rev = plant(Nested::Checkout, &replacement.join("source"), tmp.path());
        let probes = ArtifactProbes {
            open_handles: &|path| {
                if path == wt.join("target") {
                    fs::rename(path, tmp.path().join("previous-target")).unwrap();
                    fs::rename(&replacement, path).unwrap();
                } else if path == wt.join(".venv") {
                    fs::rename(path, tmp.path().join("previous-venv")).unwrap();
                }
                Some(false)
            },
            ..free_probes()
        };
        let report = reclaim_kept(
            tmp.path(),
            &issue_class(&open_issue),
            dry_run,
            Duration::ZERO,
            &probes,
            &never_stop,
        );
        assert_eq!(report.reclaimed, vec![(51, vec!["coverage".into()])], "{report:?}");
        assert!(report.failed.is_empty(), "{report:?}");
        assert!(kept_reason(&report, "target").contains("changed"));
        assert!(kept_reason(&report, ".venv").contains("identity"));
        assert_work_survives(Nested::Checkout, &wt.join("target/source"), &rev, "replacement");
        assert_eq!(wt.join("coverage").exists(), dry_run);
    }
}

/// Phase two must also handle a stale discovery result. Only the parent
/// may reclaim its child, and an unreadable path cannot establish independence.
#[test]
fn removal_keeps_a_covered_or_unresolvable_cargo_root() {
    use crate::generated_artifact::build_tree::tests::cargo_tree;

    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-49");
    for parent in ["target", "staging", "redirected"] {
        cargo_tree(&wt.join(parent).join("cargo"));
    }
    let candidates: Vec<_> = build_tree::discover_build_roots(&wt)
        .into_iter()
        .map(|root| ArtifactDir {
            class: "issue",
            num: 49,
            worktree: wt.clone(),
            name: root.rel,
            bytes: 0,
        })
        .collect();
    assert_eq!(candidates.len(), 3);
    fs::rename(wt.join("staging"), tmp.path().join("previous")).unwrap();
    fs::rename(wt.join("redirected"), tmp.path().join("original")).unwrap();
    std::os::unix::fs::symlink("target", wt.join("redirected")).unwrap();

    for dry_run in [true, false] {
        let mut report = ReclaimReport::default();
        remove(candidates.clone(), dry_run, &free_probes(), &never_stop, &mut report);
        assert!(report.removed.is_empty() && report.failed.is_empty(), "{report:?}");
        assert!(kept_reason(&report, "target/cargo").contains("covered by fixed directory target"));
        assert!(kept_reason(&report, "staging/cargo")
            .contains("cannot verify fixed directory membership"));
        assert!(kept_reason(&report, "redirected/cargo").contains("symlink"));
        assert!(wt.join("target/cargo/CACHEDIR.TAG").is_file());
    }
}

#[test]
#[serial]
fn removal_rechecks_fixed_directories_for_repositories_after_collection() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-45");
    fill(&wt.join("coverage"), 1024);
    fill(&wt.join(".venv"), 1024);
    fill(&wt.join("node_modules"), 1024);
    let probes = free_probes();
    let mut report = ReclaimReport::default();
    let candidates = collect(
        tmp.path(),
        &issue_class(&open_issue),
        SystemTime::now(),
        Duration::ZERO,
        probes.euid,
        &mut report,
    );
    assert_eq!(candidates.len(), 3, "{report:?}");

    let checkout = wt.join("coverage/source");
    let rev = plant(Nested::Checkout, &checkout, tmp.path());
    // The scan of this candidate can no longer finish without following a link.
    let moved = tmp.path().join("moved-venv");
    fs::rename(wt.join(".venv"), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, wt.join(".venv")).unwrap();
    for dry_run in [true, false] {
        let mut report = report.clone();
        remove(candidates.clone(), dry_run, &probes, &never_stop, &mut report);
        assert_eq!(report.reclaimed, vec![(45, vec!["node_modules".into()])], "{report:?}");
        assert!(kept_reason(&report, "coverage").contains("coverage/source"));
        let why = kept_reason(&report, ".venv");
        assert!(why.contains("check incomplete") && why.contains("symlink"), "{why}");
        assert!(report.failed.is_empty(), "{report:?}");
        assert_work_survives(Nested::Checkout, &checkout, &rev, "late checkout");
        assert!(wt.join(".venv").is_symlink());
        assert_eq!(wt.join("node_modules").exists(), dry_run);
    }
}

/// #17654 review: a discovered root is tied to a fixed-name directory by
/// what the volume says it is, so a spelling that no prefix comparison
/// matches is still inside it, and a different directory with a similar name
/// is still not.
#[test]
fn a_root_is_inside_a_fixed_directory_by_identity_whatever_its_spelling() {
    use crate::generated_artifact::build_tree::tests::{cargo_tree, volume_folds_case};

    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-46");
    cargo_tree(&wt.join("target/cargo"));
    cargo_tree(&wt.join("target-other"));
    assert_eq!(fixed_ancestor(&wt, "target").unwrap(), Some("target"));
    assert_eq!(fixed_ancestor(&wt, "target/cargo").unwrap(), Some("target"));
    // The same directory under a spelling that does not start with `target`.
    assert_eq!(fixed_ancestor(&wt, "src/../target/cargo").unwrap(), Some("target"));
    assert_eq!(fixed_ancestor(&wt, "target-other").unwrap(), None);
    assert_eq!(fixed_ancestor(&wt, "src").unwrap(), None);
    assert!(fixed_ancestor(&wt, "absent/cargo").is_err());

    let folds = volume_folds_case(&wt);
    // On a case-sensitive volume both spellings now exist as distinct directories.
    fs::create_dir_all(wt.join("Target/cargo")).unwrap();
    assert_eq!(fixed_ancestor(&wt, "Target/cargo").unwrap(), folds.then_some("target"));
}

/// #17654 review, end to end on the volume the test runs on: a `target`
/// stored as `Target` with a checkout under its Cargo child, and a linked
/// worktree whose gitfile is stored as `.GiT`.
///
/// Where the volume resolves names whatever their case, `Target` is the
/// fixed-name directory and `.GiT` is the gitfile Git opens: both are kept
/// whole, `Target/cargo` is no candidate of its own, and both local edits
/// survive a dry run and a real pass. Where it does not, neither is what the
/// reaper looks for: `Target/cargo` is a separate root judged on its own
/// (#17652) and `.GiT` marks nothing, which the dry run shows.
#[test]
#[serial]
fn names_the_volume_resolves_in_another_case_keep_their_directories() {
    use crate::generated_artifact::build_tree::tests::{cargo_tree, volume_folds_case};

    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-47");
    cargo_tree(&wt.join("Target/cargo"));
    let checkout = wt.join("Target/cargo/tmp/source");
    plant(Nested::Checkout, &checkout, tmp.path());
    let linked = wt.join("coverage/src");
    plant(Nested::LinkedWorktree, &linked, &tmp.path().join("outside"));
    fs::rename(linked.join(".git"), linked.join(".GiT")).unwrap();
    fill(&wt.join("node_modules"), 1024);
    let folds = volume_folds_case(tmp.path());
    let pass = |dry_run| {
        reclaim_kept(
            tmp.path(),
            &issue_class(&open_issue),
            dry_run,
            Duration::ZERO,
            &free_probes(),
            &never_stop,
        )
    };
    let listed = |report: &ReclaimReport, name: &str| {
        let kept = report.kept.iter().map(|(a, _)| a);
        kept.chain(&report.removed).any(|a| a.name == name)
    };

    if !folds {
        let report = pass(true);
        assert!(listed(&report, "Target/cargo"), "a root of its own here: {report:?}");
        assert!(!listed(&report, "target"), "{report:?}");
        assert!(report.removed.iter().any(|a| a.name == "coverage"), "{report:?}");
        return;
    }
    for dry_run in [true, false] {
        let report = pass(dry_run);
        assert_eq!(report.reclaimed, vec![(47, vec!["node_modules".into()])], "{report:?}");
        assert!(kept_reason(&report, "target").contains("cargo/tmp/source"), "{report:?}");
        assert!(kept_reason(&report, "coverage").contains("(`.git` file)"), "{report:?}");
        assert!(!listed(&report, "Target/cargo"), "{report:?}");
        assert!(report.failed.is_empty(), "{report:?}");
        for work in [&checkout, &linked] {
            let edit = fs::read_to_string(work.join("work.txt")).unwrap();
            assert_eq!(edit, "uncommitted edit\n", "{}", work.display());
        }
        assert_eq!(wt.join("node_modules").exists(), dry_run);
    }
}

/// The loss this guards against: the outer index tracks nothing under a
/// nested repository, so every earlier gate passes it. Each form, at the top
/// of `target/` and at two depths below it, in a worktree whose plain
/// `node_modules/` the same pass does take.
#[test]
#[serial]
fn a_repository_nested_in_a_target_keeps_the_whole_target() {
    for (form, form_needle) in NESTED_FORMS {
        for below in ["", "/repo", "/debug/build/x-1/out/repo"] {
            for dry_run in [true, false] {
                let tmp = tempfile::tempdir().unwrap();
                let wt = worktree(tmp.path(), "issue-40");
                let rel = format!("target{below}");
                let at = wt.join(&rel);
                let rev = plant(form, &at, &tmp.path().join("outside"));
                fill(&wt.join("target"), 1024);
                fill(&wt.join("node_modules"), 1024);

                let report = reclaim_kept(
                    tmp.path(),
                    &issue_class(&open_issue),
                    dry_run,
                    Duration::ZERO,
                    &free_probes(),
                    &never_stop,
                );

                let case = format!("{form:?} at {rel}, dry_run={dry_run}: {report:?}");
                assert_work_survives(form, &at, &rev, &case);
                assert!(wt.join("target/debug/deps/blob").is_file(), "{case}");
                assert_eq!(wt.join("node_modules").exists(), dry_run, "{case}");
                assert_eq!(
                    report.reclaimed,
                    vec![(40, vec!["node_modules".to_string()])],
                    "{case}"
                );
                assert!(report.removed.iter().all(|a| a.name != "target"), "{case}");
                assert!(report.failed.is_empty() && report.skipped.is_empty(), "{case}");
                let why = kept_reason(&report, "target");
                let named = format!("nested Git repository at {rel} {form_needle}");
                assert!(why.contains(&named), "{why:?} should contain {named:?}");
            }
        }
    }
}

/// The gap was never `target/`'s alone: every fixed-name directory goes
/// through the same loop. `.venv/src/<name>` is where `pip install -e
/// git+<url>` clones. Run through the cross-root entry point (the below-floor
/// pass and `loom-daemon clean`).
#[test]
#[serial]
fn a_repository_nested_in_any_fixed_name_directory_keeps_that_directory() {
    let names = [
        "node_modules",
        ".venv",
        ".pytest_cache",
        ".ruff_cache",
        ".mypy_cache",
        "__pycache__",
        "coverage",
    ];
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let wt = worktree(&root, "issue-41");
    let mut planted = Vec::new();
    for (i, name) in names.into_iter().enumerate() {
        let (form, form_needle) = NESTED_FORMS[i % NESTED_FORMS.len()];
        let at = wt.join(name).join("src/editable");
        let rev = plant(form, &at, &root.join(format!("outside-{i}")));
        fill(&wt.join(name), 1024);
        planted.push((name, form, form_needle, at, rev));
    }
    fill(&wt.join("target"), 1024);

    let report = with_activity_window("0", || {
        reclaim_idle_targets(std::slice::from_ref(&root), false, &free_probes(), &never_stop)
    });

    assert_eq!(report.reclaimed, vec![(41, vec!["target".to_string()])], "{report:?}");
    assert!(!wt.join("target").exists(), "the plain sibling goes");
    for (name, form, form_needle, at, rev) in planted {
        assert_work_survives(form, &at, &rev, name);
        let why = kept_reason(&report, name);
        let named = format!("nested Git repository at {name}/src/editable {form_needle}");
        assert!(why.contains(&named), "{why:?} should contain {named:?}");
    }
}

/// A subdirectory the walk cannot list may hold a repository, so the
/// directory is kept and the reason says the check did not finish, rather
/// than treating what it could not see as clean.
#[test]
#[serial]
fn a_directory_the_nested_repository_walk_cannot_finish_is_kept() {
    use crate::generated_artifact::build_tree::tests::cargo_tree;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-42");
    fill(&wt.join("target"), 1024);
    fill(&wt.join("node_modules"), 1024);
    cargo_tree(&wt.join("target/cargo"));
    let sealed = wt.join("target/cargo/tmp/sealed");
    let rev = plant(Nested::Checkout, &sealed.join("repo"), tmp.path());
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).unwrap();
    let blind = fs::read_dir(&sealed).is_err(); // false when running as root

    let report = run(tmp.path(), &open_issue);
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();

    assert_work_survives(Nested::Checkout, &sealed.join("repo"), &rev, "sealed");
    assert_eq!(report.reclaimed, vec![(42, vec!["node_modules".to_string()])], "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    let why = kept_reason(&report, "target");
    if blind {
        assert!(why.contains("check incomplete"), "{why}");
        assert!(why.contains("cannot list target/cargo/tmp/sealed:"), "{why}");
    } else {
        assert!(why.contains("nested Git repository at target/cargo/tmp/sealed/repo"), "{why}");
    }
}

/// Build output carries Git-flavoured names that are not a repository, and a
/// symlink to one is neither walked into nor removed with the directory. None
/// of them keeps an ordinary `target/`.
#[test]
#[serial]
fn git_flavoured_names_that_are_not_a_repository_do_not_keep_a_target() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = worktree(tmp.path(), "issue-43");
    let target = wt.join("target");
    fill(&target, 1024);
    fs::write(target.join(".gitignore"), "*\n").unwrap();
    fs::write(target.join("debug/.gitattributes"), "* -diff\n").unwrap();
    fs::create_dir_all(target.join("debug/.github/workflows")).unwrap();
    fs::create_dir_all(target.join("debug/build/a-1/out/objects")).unwrap();
    fs::write(target.join("debug/commondir"), "../shared").unwrap();
    fs::create_dir_all(target.join("debug/build/b-1/out")).unwrap();
    fs::write(target.join("debug/build/b-1/out/HEAD"), "ref: refs/heads/main\n").unwrap();
    let outside = tmp.path().join("outside");
    let rev = outside_repo(&outside);
    std::os::unix::fs::symlink(&outside, target.join("debug/linked-repo")).unwrap();

    let report = run(tmp.path(), &open_issue);

    assert!(!target.exists(), "{report:?}");
    assert_eq!(report.reclaimed, vec![(43, vec!["target".to_string()])]);
    assert!(report.kept.is_empty(), "{:?}", report.kept);
    assert_eq!(git(&outside, &["rev-parse", "HEAD"]), rev, "the link target is untouched");
    assert_eq!(git(&outside, &["status", "--porcelain"]), "");
}
