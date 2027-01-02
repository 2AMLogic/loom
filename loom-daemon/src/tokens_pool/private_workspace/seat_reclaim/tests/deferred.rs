//! Fetches wait for every removal that needs none, and what a pass keeps is
//! sized by keep reason (#18062).

use std::cell::Cell;
use std::time::{Duration as StdDuration, Instant};

use super::super::deferred::{time_left, EXTRA_WORK_WINDOW};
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
    assert_eq!(asked.get(), 2, "the second look reuses the forge's answer");
}

#[test]
fn a_budget_spent_on_removals_leaves_nothing_to_fetch_with() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (behind, head, ready) = behind_listed_before_ready(&volume);
    let budget = Budget::parse(Some("3600000"));
    // The last removal of the first look is under way when time runs out.
    let lookup = |_: &Path, _: &str, branch: &str, _: &str| match branch {
        "feature/issue-a" => beyond(30, &head),
        _ => {
            SCRIPTED_BUDGET.set(Some((budget.0.unwrap(), 0)));
            PrAtHead::Merged(merged_days_ago(30))
        }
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

    assert!(behind.exists() && !ready.exists(), "{outcome:?}");
    assert!(!holds(&volume.repo(), &head), "nothing was fetched");
    assert!(outcome.budget_exhausted, "{outcome:?}");
    assert_eq!(outcome.preserved, [MERGED_PR_HEAD_MISSING], "{outcome:?}");
    assert_eq!(outcome.checkouts.len(), 1, "{outcome:?}");
    assert_eq!(outcome.checkouts[0].bytes, None, "unsized, not zero");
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
    let totals = kept_by_reason(&notes);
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
    let notes = [
        note("a", "PR still open", Some(10)),
        note("b", "PR still open", Some(20)),
        note("c", "PR still open", None),
        note("d", "contains a nested Git repository (target/a)", Some(1)),
        note("e", "contains a nested Git repository (target/b)", Some(2)),
        failed,
    ];
    let totals = kept_by_reason(&notes);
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
    let total: u64 = kept_by_reason(&outcome.checkouts)
        .values()
        .map(|held| held.bytes)
        .sum();
    assert_eq!(total, outer + inner);
}
