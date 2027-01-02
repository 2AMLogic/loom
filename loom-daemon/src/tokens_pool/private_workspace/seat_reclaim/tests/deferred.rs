//! Fetches wait for every removal that needs none, and what a pass keeps is
//! sized by keep reason (#18062).

use std::cell::Cell;
use std::time::{Duration as StdDuration, Instant};

use super::super::deferred::{keep_or_defer, second_look, time_left, Pass, EXTRA_WORK_WINDOW};
use super::super::kept_bytes::{describe_kept, kept_by_reason, measure, KeptHeld};
use super::*;

/// A pushed worktree whose merged PR's final head was made on the forge
/// afterwards, so this clone lacks it.
fn worktree_behind_its_merged_head(volume: &Volume, name: &str) -> (PathBuf, String) {
    let path = volume.worktree(name, true);
    let tip = raw_git(&path, &["rev-parse", "HEAD"]);
    let tree = raw_git(&volume.remote, &["rev-parse", "main^{tree}"]);
    let head = raw_git(&volume.remote, &["commit-tree", &tree, "-m", "final", "-p", &tip]);
    // Only the pull ref still names it, as after a squash merge.
    raw_git(&volume.remote, &["update-ref", "refs/pull/1/head", &head]);
    let branch = format!("refs/heads/feature/{name}");
    raw_git(&volume.remote, &["update-ref", &branch, &head]);
    assert!(!holds(&volume.repo(), &head), "the fixture's clone must lack the head");
    (path, head)
}

/// `issue-a`, which needs a fetch, and `issue-z`, which does not. Git lists
/// `issue-a` first, so fetching inline would put it ahead of the other.
fn behind_listed_before_ready(volume: &Volume) -> (PathBuf, String, PathBuf) {
    // First: making a pushed worktree fetches the origin's branches, which
    // would bring in the head the other one must lack.
    let ready = volume.worktree("issue-z", true);
    let (behind, head) = worktree_behind_its_merged_head(volume, "issue-a");
    let listed: Vec<PathBuf> = repository::worktree_entries(&volume.repo())
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    let position = |name: &str| listed.iter().position(|path| path.ends_with(name)).unwrap();
    assert!(position("issue-a") < position("issue-z"), "{listed:?}");
    (behind, head, ready)
}

fn holds(repo: &Path, commit: &str) -> bool {
    git_command(repo, &["cat-file", "-e", commit])
        .status()
        .unwrap()
        .success()
}

#[test]
fn a_checkout_that_needs_a_fetch_is_removed_after_those_that_do_not() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    let asked = Cell::new(0);
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| {
        asked.set(asked.get() + 1);
        match branch {
            "feature/issue-a" => beyond(30, &head),
            _ => PrAtHead::Merged(merged_days_ago(30)),
        }
    };

    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert!(!behind.exists() && !ready.exists(), "{outcome:?}");
    let order: Vec<&str> = outcome
        .removed
        .iter()
        .map(|item| item.path.as_str())
        .collect();
    assert_eq!(
        order,
        [
            "repo/.loom/worktrees/issue-z",
            "repo/.loom/worktrees/issue-a"
        ]
    );
    assert_eq!((outcome.worktrees_scanned, outcome.worktrees_removed), (2, 2));
    assert!(outcome.checkouts.is_empty(), "{outcome:?}");
    assert_eq!(asked.get(), 3, "the retry checks the branch again");
}

/// The branch can acquire a new PR while its local name and tip stay put.
#[test]
fn a_deferred_removal_requires_fresh_branch_evidence_inside_the_budget() {
    use crate::gh_invocation::read_deadline;

    let _fork = super::super::super::tests::fork_guard();
    for (fresh, reason) in [
        (PrAtHead::Open, "PR still open"),
        (PrAtHead::Unknown, "PR status unknown"),
    ] {
        let volume = Volume::new();
        let (behind, head, ready) = behind_listed_before_ready(&volume);
        let tip = raw_git(&behind, &["rev-parse", "HEAD"]);
        let budget = Budget::parse(Some("30000"));
        let reused = Cell::new(false);
        let refreshed = Cell::new(false);
        let lookup = |_: &Path, _: &str, branch: &str, at: &str| match branch {
            "feature/issue-a" => {
                assert_eq!(at, tip);
                if !reused.get() {
                    return beyond(30, &head);
                }
                assert!(!ready.exists());
                assert_eq!(
                    read_deadline::budget_at(budget.0.unwrap()),
                    read_deadline::Budget::Passed
                );
                refreshed.set(true);
                fresh.clone()
            }
            "feature/issue-z" => {
                raw_git(&volume.remote, &["checkout", "-q", "feature/issue-a"]);
                raw_git(&volume.remote, &["commit", "-q", "--allow-empty", "-m", "new PR"]);
                reused.set(true);
                PrAtHead::Merged(merged_days_ago(30))
            }
            _ => panic!("unexpected branch {branch}"),
        };
        let outcome = seat_reclaim_with(
            &volume.root,
            &args(0, 3600),
            &lookup,
            &no_pr,
            Utc::now(),
            &budget,
            &|_| Some(false),
        )
        .unwrap();

        assert!(refreshed.get(), "{outcome:?}");
        assert!(behind.exists() && !ready.exists(), "{outcome:?}");
        assert_eq!(outcome.preserved, [reason]);
        assert_eq!(outcome.worktrees_removed, 1);
    }
}

fn expire_during_measurement(volume: &Volume, head: &str, nth: usize) -> SeatReclaimOutcome {
    let budget = spent_while_measuring(nth);
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| match branch {
        "feature/issue-a" => beyond(30, head),
        _ => PrAtHead::Merged(merged_days_ago(30)),
    };

    let outcome = seat_reclaim_with(
        &volume.root,
        &args(0, 3600),
        &lookup,
        &no_pr,
        Utc::now(),
        &budget,
        &|_| Some(false),
    )
    .unwrap();
    SCRIPTED_BUDGET.set(None);
    outcome
}

#[test]
fn a_budget_spent_on_removals_leaves_nothing_to_fetch_with() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    let outcome = expire_during_measurement(&volume, &head, 1);

    assert!(behind.exists() && ready.exists(), "{outcome:?}");
    assert!(!holds(&volume.repo(), &head), "nothing was fetched");
    assert!(outcome.budget_exhausted, "{outcome:?}");
    assert_eq!(outcome.preserved, ["worktree removal budget exhausted", MERGED_PR_HEAD_MISSING]);
    assert!(outcome.checkouts.iter().all(|note| note.bytes.is_none()));
}

#[test]
fn a_budget_spent_measuring_the_last_retry_keeps_the_checkout() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    let outcome = expire_during_measurement(&volume, &head, 2);

    assert!(behind.exists() && !ready.exists(), "{outcome:?}");
    assert!(holds(&volume.repo(), &head), "the retry reached the fetch");
    assert_eq!(outcome.worktrees_removed, 1);
    assert!(outcome.budget_exhausted, "{outcome:?}");
    assert_eq!(outcome.preserved, ["worktree removal budget exhausted"]);
    assert_eq!(outcome.checkouts[0].bytes, None);
}

fn note(path: &str, reason: &str, bytes: Option<u64>) -> CheckoutNote {
    CheckoutNote {
        path: path.into(),
        disposition: PRESERVED.into(),
        reason: reason.into(),
        bytes,
    }
}

fn held(worktrees: usize, bytes: u64, unsized_worktrees: usize) -> KeptHeld {
    KeptHeld {
        worktrees,
        bytes,
        unsized_worktrees,
    }
}

#[test]
fn a_checkout_there_was_no_time_to_size_is_unsized_not_zero() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("kept")).unwrap();
    std::fs::write(root.join("kept/file"), [0u8; 100]).unwrap();
    let mut notes = vec![note("kept", "PR still open", None)];

    let later = Instant::now() + EXTRA_WORK_WINDOW;
    measure(&root, &mut notes, &Budget::parse(Some("0")), later);
    measure(&root, &mut notes, &Budget::parse(None), Instant::now());
    assert_eq!(notes[0].bytes, None);
    let totals = kept_by_reason([&SeatReclaimOutcome {
        checkouts: notes.clone(),
        ..SeatReclaimOutcome::default()
    }]);
    assert_eq!(totals["PR still open"], held(1, 0, 1));
    assert_eq!(describe_kept(&totals), "\"PR still open\": 1 worktree(s), unsized");

    measure(&root, &mut notes, &Budget::parse(None), later);
    assert_eq!(notes[0].bytes, Some(100));
}

#[test]
fn fetching_and_sizing_stop_with_the_window_and_with_the_budget() {
    let unbounded = Budget::parse(None);
    let limit = StdDuration::from_secs(5);
    let later = Instant::now() + EXTRA_WORK_WINDOW;
    assert_eq!(time_left(&unbounded, later, limit), Some(limit));
    assert_eq!(time_left(&unbounded, Instant::now(), limit), None);
    assert_eq!(time_left(&Budget::parse(Some("0")), later, limit), None);
    assert!(EXTRA_WORK_WINDOW < crate::tokens_pool::docker_cli::DOCKER_RUN_TIMEOUT);
}

#[test]
fn held_bytes_are_totalled_by_reason() {
    let mut failed = note("f", "workspace Git worktree failed", Some(5));
    failed.disposition = REMOVAL_FAILED.into();
    let notes = vec![
        note("a", "PR still open", Some(10)),
        note("b", "PR still open", Some(20)),
        note("c", "PR still open", None),
        note("d", "contains a nested Git repository (target/a)", Some(1)),
        note("e", "contains a nested Git repository (target/b)", Some(2)),
        failed,
    ];
    let totals = kept_by_reason([&SeatReclaimOutcome {
        checkouts: notes,
        ..SeatReclaimOutcome::default()
    }]);
    assert_eq!(totals.len(), 3, "{totals:?}");
    assert_eq!(totals["PR still open"], held(3, 30, 1));
    assert_eq!(totals["contains a nested Git repository"], held(2, 3, 0));
    assert_eq!(totals["removal failed"], held(1, 5, 0));
}

#[test]
fn a_walk_sizes_each_kept_checkout_once() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let outer = volume.worktree("issue-38", true);
    let inner = outer.join("inner");
    raw_git(
        &volume.repo(),
        &[
            "worktree",
            "add",
            "-b",
            "feature/inner",
            inner.to_str().unwrap(),
        ],
    );
    std::fs::write(outer.join("outer-build"), vec![0u8; 100_000]).unwrap();
    std::fs::write(inner.join("inner-build"), vec![0u8; 300_000]).unwrap();
    let lookup = |_: &Path, _: &str, _: &str, _: &str| PrAtHead::Open;

    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    let bytes = |name: &str| {
        let path = format!("repo/.loom/worktrees/{name}");
        let note = outcome.checkouts.iter().find(|note| note.path == path);
        note.and_then(|note| note.bytes).unwrap()
    };
    let (outer, inner) = (bytes("issue-38"), bytes("issue-38/inner"));
    assert!((100_000..200_000).contains(&outer), "the inner checkout is not in it: {outer}");
    assert!((300_000..400_000).contains(&inner), "{inner}");
    let total: u64 = kept_by_reason([&outcome])
        .values()
        .map(|held| held.bytes)
        .sum();
    assert_eq!(total, outer + inner);
}

#[test]
fn duplicate_registrations_keep_both_diagnostics_but_charge_the_path_once_per_seat() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let path = volume.worktree("issue-1", true).canonicalize().unwrap();
    raw_git(&path, &["worktree", "lock", path.to_str().unwrap()]);
    volume.worktree("stale", true);
    // The old registration points at the same directory as the live one.
    std::fs::write(
        volume.repo().join(".git/worktrees/stale/gitdir"),
        format!("{}/.git\n", path.display()),
    )
    .unwrap();
    ignore_locally(&volume.repo(), "output");
    std::fs::write(path.join("output"), vec![0u8; 100_000]).unwrap();
    let lookup = |_: &Path, _: &str, _: &str, _: &str| PrAtHead::Open;
    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    let notes = &outcome.checkouts;
    assert_eq!(notes.len(), 2, "{outcome:?}");
    assert_eq!(notes[0].path, notes[1].path);
    assert_ne!(notes[0].reason, notes[1].reason);
    let bytes = crate::fs_util::dir_size_bytes(&path).unwrap();
    assert_eq!(notes[0].bytes, Some(bytes));
    assert_eq!(notes[1].bytes, None);
    let seat = kept_by_reason([&outcome]);
    assert_eq!(seat.len(), 1);
    assert_eq!(seat[&notes[0].reason], held(1, bytes, 0));
    let other = outcome.clone();
    let walk = kept_by_reason([&outcome, &other]);
    assert_eq!(walk[&notes[0].reason], held(2, bytes * 2, 0));
}

/// #17893: another branch at the same commit has a merge record of its own, so
/// the answer about the first look's branch says nothing about it.
#[test]
fn a_checkout_switched_to_another_branch_between_the_looks_is_asked_about_again() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    let asked = std::cell::RefCell::new(Vec::new());
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| {
        asked.borrow_mut().push(branch.to_owned());
        match branch {
            "feature/issue-a" => beyond(30, &head),
            "feature/issue-z" => {
                raw_git(&behind, &["checkout", "-q", "-b", "feature/switched"]);
                PrAtHead::Merged(merged_days_ago(30))
            }
            _ => PrAtHead::Open,
        }
    };

    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert!(behind.exists() && !ready.exists(), "{outcome:?}");
    assert_eq!(asked.into_inner(), ["feature/issue-a", "feature/issue-z", "feature/switched"]);
    assert_eq!(outcome.preserved, ["PR still open"], "{outcome:?}");
}

/// `issue-a`, whose `ORIG_HEAD` the origin publishes only through a merge this
/// clone has not fetched. Returns the path and that merge.
fn orig_head_behind_an_unfetched_merge(volume: &Volume) -> (PathBuf, String) {
    let path = volume.worktree("issue-a", true);
    let tip = raw_git(&path, &["rev-parse", "HEAD"]);
    raw_git(&path, &["commit", "-q", "--allow-empty", "-m", "published via main"]);
    let remote = volume.remote.to_str().unwrap();
    raw_git(&path, &["push", "-q", remote, "HEAD:refs/heads/side"]);
    // Newer Git (seen with 2.56) records a push to the remote's path as
    // `origin/side`, which would already prove the commit published.
    raw_git(&path, &["update-ref", "-d", "refs/remotes/origin/side"]);
    raw_git(&path, &["reset", "-q", "--hard", &tip]);
    raw_git(&volume.remote, &["merge", "-q", "--no-ff", "side", "-m", "merge"]);
    raw_git(&volume.remote, &["branch", "-D", "side"]);
    let merge = raw_git(&volume.remote, &["rev-parse", "main"]);
    (path, merge)
}

/// Whether the clone's own store has `commit`, without the lazy fetch a
/// partial clone answers [`holds`] with.
fn stores(repo: &Path, commit: &str) -> bool {
    raw_git(repo, &["cat-file", "--batch-all-objects", "--batch-check"]).contains(commit)
}

fn enable_lazy_fetch(volume: &Volume) {
    for (key, value) in [
        ("uploadpack.allowFilter", "true"),
        ("uploadpack.allowAnySHA1InWant", "true"),
    ] {
        raw_git(&volume.remote, &["config", key, value]);
    }
    for (key, value) in [
        ("core.repositoryFormatVersion", "1"),
        ("extensions.partialClone", "origin"),
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialCloneFilter", "blob:none"),
    ] {
        raw_git(&volume.repo(), &["config", key, value]);
    }
}

fn point_tracking_ref_at_missing_tip(volume: &Volume, name: &str, head: &str) {
    // Only update-ref may see the object. The tracking ref survives without it.
    let tracking = format!("refs/remotes/origin/{name}");
    assert!(git_command(&volume.repo(), &["update-ref", &tracking, head])
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", volume.remote.join(".git/objects"))
        .status()
        .unwrap()
        .success());
}

#[test]
fn a_missing_tracking_tip_never_fetches_ahead_of_a_ready_sibling() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let repo = volume.repo();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    let unpublished = volume.worktree("issue-b", false);
    point_tracking_ref_at_missing_tip(&volume, "newer", &head);
    enable_lazy_fetch(&volume);
    // A missing positive input must still fail the reachability check.
    assert!(repository::ahead_of_origin(&repo, &head).is_err());
    assert!(!stores(&repo, &head));
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| {
        if ready.exists() {
            assert!(!stores(&repo, &head), "lazy fetch before looking up {branch}");
        }
        match branch {
            "feature/issue-a" => beyond(30, &head),
            "feature/issue-z" => PrAtHead::Merged(merged_days_ago(30)),
            _ => panic!("unpublished checkout reached the forge"),
        }
    };

    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert!(!ready.exists() && !behind.exists(), "{outcome:?}");
    assert!(unpublished.exists());
    assert_eq!(outcome.preserved, ["unpushed commits on HEAD"]);
    assert!(stores(&repo, &head));
    assert_eq!(outcome.removed[0].path, "repo/.loom/worktrees/issue-z");
    assert_eq!(outcome.removed[1].path, "repo/.loom/worktrees/issue-a");
}

#[test]
fn a_missing_tracking_tip_can_be_the_only_proof_that_head_was_pushed() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let repo = volume.repo();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    // The first retry gets the missing object, but it cannot clear this draft.
    let unpublished = volume.worktree("issue-0", false);
    point_tracking_ref_at_missing_tip(&volume, "feature/issue-a", &head);
    enable_lazy_fetch(&volume);
    assert_eq!(repository::ahead_of_origin(&behind, "HEAD").unwrap(), 1);
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| match branch {
        "feature/issue-z" => {
            assert!(!stores(&repo, &head));
            PrAtHead::Merged(merged_days_ago(30))
        }
        "feature/issue-a" => {
            assert!(!ready.exists() && stores(&repo, &head));
            beyond(30, &head)
        }
        _ => panic!("unpublished checkout reached the forge"),
    };
    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert!(!behind.exists() && !ready.exists(), "{outcome:?}");
    assert!(unpublished.exists());
    assert_eq!(outcome.preserved, ["unpushed commits on HEAD"]);
    assert_eq!(outcome.removed[0].path, "repo/.loom/worktrees/issue-z");
    assert_eq!(outcome.removed[1].path, "repo/.loom/worktrees/issue-a");
}

#[test]
fn a_failed_tracking_tip_fetch_cannot_clear_the_checkout() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    point_tracking_ref_at_missing_tip(&volume, "feature/issue-a", &head);
    std::fs::rename(&volume.remote, volume.remote.with_extension("offline")).unwrap();
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| {
        assert_eq!(branch, "feature/issue-z");
        PrAtHead::Merged(merged_days_ago(30))
    };

    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert!(behind.exists() && !ready.exists(), "{outcome:?}");
    assert_eq!(outcome.preserved, ["unpushed commits on HEAD"]);
    assert!(!stores(&volume.repo(), &head));
}

#[test]
fn an_unfetched_main_can_publish_both_head_and_orig_head() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let repo = volume.repo();
    let ready = volume.worktree("issue-z", true);
    let (behind, merge) = orig_head_behind_an_unfetched_merge(&volume);
    raw_git(&volume.remote, &["branch", "-D", "feature/issue-a"]);
    raw_git(&repo, &["branch", "-dr", "origin/feature/issue-a"]);
    point_tracking_ref_at_missing_tip(&volume, "main", &merge);
    assert_eq!(repository::ahead_of_origin(&behind, "HEAD").unwrap(), 1);
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| {
        if branch == "feature/issue-z" {
            assert!(!stores(&repo, &merge));
        }
        PrAtHead::Merged(merged_days_ago(30))
    };
    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert!(!behind.exists() && !ready.exists(), "{outcome:?}");
    assert!(stores(&repo, &merge));
    assert_eq!(outcome.removed[0].path, "repo/.loom/worktrees/issue-z");
    assert_eq!(outcome.removed[1].path, "repo/.loom/worktrees/issue-a");
}

#[test]
fn an_open_pr_accounts_for_the_bytes_even_when_orig_head_may_be_published() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (path, merge) = orig_head_behind_an_unfetched_merge(&volume);
    let outcome = seat_reclaim(
        &volume.root,
        &args(0, 3600),
        &|_, _, _, _| PrAtHead::Open,
        &no_pr,
        Utc::now(),
    )
    .unwrap();

    assert!(path.exists() && !stores(&volume.repo(), &merge));
    assert_eq!(outcome.preserved, ["PR still open"]);
    let bytes = crate::fs_util::dir_size_bytes(&path).unwrap();
    assert_eq!(kept_by_reason([&outcome])["PR still open"], held(1, bytes, 0));
}

#[test]
fn a_missing_rename_blob_keeps_the_dirty_checkout_without_stopping_the_pass() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let ready = volume.worktree("issue-z", true);
    let dirty = volume.worktree("issue-a", true);
    // B exists only on the origin. Staging a similar C and moving HEAD to the
    // published commit makes rename detection need B's contents.
    raw_git(&volume.remote, &["checkout", "-q", "feature/issue-a"]);
    std::fs::write(volume.remote.join("b"), "one\ntwo\nthree\nfour\nold\n").unwrap();
    raw_git(&volume.remote, &["add", "b"]);
    raw_git(&volume.remote, &["commit", "-q", "-m", "add b"]);
    let blob = raw_git(&volume.remote, &["rev-parse", "HEAD:b"]);
    enable_lazy_fetch(&volume);
    raw_git(&dirty, &["fetch", "-q", "--filter=blob:none", "origin"]);
    std::fs::write(dirty.join("c"), "one\ntwo\nthree\nfour\nnew\n").unwrap();
    raw_git(&dirty, &["add", "c"]);
    raw_git(&dirty, &["reset", "--soft", "origin/feature/issue-a"]);
    assert!(!stores(&dirty, &blob));
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| {
        assert_eq!(branch, "feature/issue-z");
        PrAtHead::Merged(merged_days_ago(30))
    };
    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert!(outcome.inspection_error.is_none(), "{outcome:?}");
    assert!(dirty.exists() && !ready.exists(), "{outcome:?}");
    assert_eq!(outcome.preserved, ["uncommitted changes in worktree"]);
    assert_eq!(repository::worktree_status(&dirty).unwrap(), ["D  b", "A  c"]);
    assert!(!stores(&dirty, &blob));
}

#[test]
fn a_partial_clone_fetches_nothing_before_the_second_look() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let repo = volume.repo();
    let ready = volume.worktree("issue-z", true);
    let (behind, merge) = orig_head_behind_an_unfetched_merge(&volume);
    enable_lazy_fetch(&volume);
    let fetched_early = Cell::new(None);
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| {
        if branch == "feature/issue-z" {
            fetched_early.set(Some(stores(&repo, &merge)));
        }
        PrAtHead::Merged(merged_days_ago(30))
    };

    let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, &no_pr, Utc::now()).unwrap();

    assert_eq!(fetched_early.get(), Some(false), "{outcome:?}");
    assert!(!behind.exists() && !ready.exists(), "{outcome:?}");
    let last = outcome.removed.last().map(|item| item.path.as_str());
    assert_eq!(last, Some("repo/.loom/worktrees/issue-a"), "{outcome:?}");
}

/// The second look lists the origin's refs again, and an origin that stalls
/// there must not outlast the budget, and with it the pass's report.
#[test]
fn an_origin_that_stalls_the_second_look_is_cut_off_with_the_budget() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (path, _) = orig_head_behind_an_unfetched_merge(&volume);
    // Leave the Git connection queued without a reply. Close the listener
    // after ten seconds even if the listing regresses to an unbounded read.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let repository = format!("git://{}/repo", listener.local_addr().unwrap());
    raw_git(&volume.repo(), &["remote", "set-url", "origin", &repository]);

    let root = volume.root.canonicalize().unwrap();
    let repo = root.join("repo");
    let entries = repository::worktree_entries(&repo).unwrap();
    let entry = entries
        .iter()
        .find(|entry| entry.path.ends_with("issue-a"))
        .unwrap();
    let clone = CloneUnderInspection {
        root: &root,
        path: &repo,
        repository: &repository,
        checkout_ancestors: &BTreeSet::new(),
    };
    let checkout = RegisteredCheckout {
        entry,
        canonical: path.canonicalize().ok(),
        id: "issue-a".into(),
    };
    let mut outcome = SeatReclaimOutcome::default();
    let Inspected::Deferred(deferred) =
        keep_or_defer(Look::Local, &mut outcome, "issue-a", "first reason", None)
    else {
        panic!("the first look defers");
    };
    let retries = vec![Retry::new(&clone, &checkout, deferred)];
    let (done, wait) = std::sync::mpsc::channel();
    let origin = std::thread::spawn(move || {
        let _ = wait.recv_timeout(StdDuration::from_secs(10));
        listener.set_nonblocking(true).unwrap();
        listener.accept().is_ok()
    });
    let started = Instant::now();
    let budget = Budget(Some(started + StdDuration::from_secs(2)));
    let pass = Pass {
        root: &root,
        args: &args(0, 3600),
        pr_at_head: &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
        pr_by_number: &no_pr,
        now: Utc::now(),
        budget: &budget,
        until: started + EXTRA_WORK_WINDOW,
    };
    second_look(&pass, retries, &mut outcome);

    let _ = done.send(());
    assert!(origin.join().unwrap(), "the origin was never asked: {outcome:?}");
    assert!(started.elapsed() < StdDuration::from_secs(8), "{:?}", started.elapsed());
    assert!(path.exists(), "{outcome:?}");
    assert_eq!(outcome.preserved, ["first reason"], "{outcome:?}");
    assert!(outcome.budget_exhausted, "{outcome:?}");
}

const SIZED_ROOT_ENV: &str = "LOOM_TEST_SIZED_ROOT";

/// The child half of the test below, under its descriptor limit.
#[test]
fn a_tree_wider_than_the_descriptor_limit_is_sized_child() {
    let Some(root) = std::env::var_os(SIZED_ROOT_ENV).map(PathBuf::from) else {
        return;
    };
    let mut notes = vec![note("kept", "PR still open", None)];
    let until = Instant::now() + EXTRA_WORK_WINDOW;
    measure(&root, &mut notes, &Budget::parse(None), until);
    println!("sized: {:?}", notes[0].bytes);
}

#[test]
fn a_tree_wider_than_the_descriptor_limit_is_sized() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    for index in 0..200 {
        let directory = root.join(format!("kept/unit-{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("output"), [0u8; 100]).unwrap();
    }
    let me = std::thread::current().name().unwrap().to_owned();
    let output = Command::new("sh")
        .args(["-c", "ulimit -n 64 && exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{me}_child"), "--nocapture"])
        .env(SIZED_ROOT_ENV, &root)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("sized: Some(20000)"), "{said}");
}

/// A report from an image that predates the identified records names only the
/// preserve wording; its checkouts are held all the same.
#[test]
fn an_older_reports_kept_checkouts_are_counted_as_unsized() {
    let older = SeatReclaimOutcome {
        preserved: vec!["PR still open".into(); 2],
        ..SeatReclaimOutcome::default()
    };
    let current = SeatReclaimOutcome {
        preserved: vec!["PR still open".into()],
        checkouts: vec![note("a", "PR still open", Some(200))],
        ..SeatReclaimOutcome::default()
    };
    let logs = crate::test_log_capture::capture_logs(|| {
        report_seat("agent-1", &older, StdDuration::from_secs(1));
        let seats = [("agent-1", older.clone()), ("agent-2", current.clone())]
            .map(|(account, outcome)| SeatWalkResult {
                account: account.into(),
                result: Ok(outcome),
                elapsed: StdDuration::from_secs(1),
                image: None,
            })
            .into();
        let report = SeatReclaimReport {
            skipped: None,
            seats,
        };
        report_walk(Path::new("/origin"), &report, StdDuration::from_secs(1));
    });
    let lines = lines_at(&logs, log::Level::Info);
    for expected in [
        "seat agent-1 holds, by keep reason: \"PR still open\": 2 worktree(s), unsized".to_owned(),
        format!(
            "walk holds, by keep reason: \"PR still open\": 3 worktree(s), {} + 2 unsized",
            crate::fs_util::human_size(200)
        ),
    ] {
        assert!(lines.iter().any(|line| line.contains(&expected)), "{expected}: {logs:?}");
    }
}
