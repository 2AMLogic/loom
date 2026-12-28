//! #17848: a directory under `work/` that no identity record names is left in
//! place. Only a standalone checkout permits the rest of the seat to be reclaimed.

use super::*;
use std::os::unix::fs::symlink;

const MISSING: &str = "clone identity record missing";
const UNSAFE: &str = "clone directory name is not a safe segment";

/// A checkout of a session's own at `work/<name>`, with no identity record.
fn scratch(volume: &Volume, name: &str) -> PathBuf {
    let path = volume.root.join("work").join(name);
    std::fs::create_dir_all(&path).unwrap();
    raw_git(&path, &["init", "-b", "main"]);
    configure(&path);
    std::fs::write(path.join("draft"), "unpublished draft").unwrap();
    path
}

fn assert_draft_intact(dir: &Path) {
    assert!(dir.join(".git").symlink_metadata().is_ok());
    assert_eq!(std::fs::read_to_string(dir.join("draft")).unwrap(), "unpublished draft");
}

/// The marker every whole-clone removal's residue keeps until last.
fn mark_evicted(residue: &Path) {
    let marker = residue.join(repository::TREE_EVICTED_MARKER);
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(marker, "1\n").unwrap();
}

/// A review checkout that is otherwise eligible for removal.
fn eligible(volume: &Volume, name: &str) -> PathBuf {
    let repo = volume.repo();
    let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
    detached_review_checkout(&repo, name, &tip, 99)
}

/// A pass in which every review checkout's PR merged long ago.
fn pass(volume: &Volume) -> SeatReclaimOutcome {
    seat_reclaim(
        &volume.root,
        &args(0, 0),
        &|_, _, _, _| PrAtHead::NoPr,
        &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
        Utc::now(),
    )
    .unwrap()
}

fn assert_completed(outcome: &SeatReclaimOutcome) {
    assert!(outcome.inspection_error.is_none(), "{outcome:?}");
    assert!(outcome.clone_inspection_error.is_none(), "{outcome:?}");
}

fn note(path: &str, reason: &str) -> CheckoutNote {
    CheckoutNote {
        path: path.into(),
        disposition: PRESERVED.into(),
        reason: reason.into(),
    }
}

#[test]
fn unrecorded_and_unsafe_named_checkouts_are_left_in_place_and_the_rest_is_reclaimed() {
    let _fork = super::super::super::tests::fork_guard();
    for (name, reason) in [("notes", MISSING), ("Review Project", UNSAFE)] {
        let volume = Volume::new();
        let directory = scratch(&volume, name);
        let control = eligible(&volume, "finished");

        let outcome = pass(&volume);

        assert_completed(&outcome);
        assert!(!control.exists(), "{outcome:?}");
        assert_eq!(outcome.worktrees_removed, 1);
        assert_draft_intact(&directory);
        let relative = format!("work/{name}");
        assert_eq!(outcome.unattributed, [note(&relative, reason)]);
        let logs = crate::test_log_capture::capture_logs(|| {
            report_seat("fixture-seat", &outcome, std::time::Duration::from_secs(1));
        });
        assert!(
            lines_at(&logs, log::Level::Info)
                .iter()
                .any(|line| line.contains(&relative) && line.contains(reason)),
            "{logs:?}"
        );
    }
}

#[test]
fn a_standalone_clone_without_a_record_allows_unrelated_reclaim() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (notes, record, _) = volume.additional_clone("notes");
    std::fs::remove_file(record).unwrap();
    let control = eligible(&volume, "finished");
    let outcome = pass(&volume);
    assert_completed(&outcome);
    assert_eq!(outcome.unattributed, [note("work/notes", MISSING)]);
    assert_eq!(outcome.worktrees_removed, 1, "{outcome:?}");
    assert!(!control.exists());
    assert_eq!(raw_git(&notes, &["show", "HEAD:fixture"]), "payload-notes");
}

/// An unfamiliar checkout can depend on any part of the seat. Check that
/// even unrelated, otherwise eligible removals are deferred for this pass.
fn assert_set_aside(volume: &Volume) {
    let control = eligible(volume, "finished");
    let stale = stale_scratch(&volume.root);
    let outcome = pass(volume);
    assert_completed(&outcome);
    assert!(
        outcome
            .unattributed
            .iter()
            .any(|note| { note.path == "work/notes" && note.disposition == PRESERVED }),
        "{outcome:?}"
    );
    assert!(outcome.removed.is_empty(), "{outcome:?}");
    assert_eq!(outcome.bytes, 0, "{outcome:?}");
    assert!(control.is_dir() && stale.is_file(), "{outcome:?}");
}

fn separate_checkout(volume: &Volume, remote: &Path) -> (PathBuf, PathBuf) {
    let notes = scratch(volume, "notes");
    let nested = notes.join("nested");
    let gitdir = volume._temp.path().join("separate");
    raw_git(
        &notes,
        &[
            "clone",
            "--no-local",
            "--separate-git-dir",
            gitdir.to_str().unwrap(),
            remote.to_str().unwrap(),
            nested.to_str().unwrap(),
        ],
    );
    assert!(nested.join(".git").is_file());
    (nested, gitdir)
}

#[test]
fn a_separate_git_directory_keeps_its_locked_checkout_inside_removal_residue() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (nested, _) = separate_checkout(&volume, &volume.remote);
    let residue = volume.root.join("work/.removing-gone");
    mark_evicted(&residue);
    let child = residue.join("locked");
    raw_git(
        &nested,
        &[
            "worktree",
            "add",
            "--detach",
            "--lock",
            child.to_str().unwrap(),
        ],
    );
    std::fs::write(child.join("draft"), "unpublished draft").unwrap();
    let listing = || raw_git(&nested, &["worktree", "list", "--porcelain", "-z"]);
    let before = listing();
    assert!(repository::worktree_entries(&nested)
        .unwrap()
        .iter()
        .any(|entry| { entry.path == child && entry.locked }));

    assert_set_aside(&volume);

    assert_eq!(listing(), before);
    assert_draft_intact(&child);
    assert!(residue.join(repository::TREE_EVICTED_MARKER).is_file());
}

#[test]
fn a_separate_git_directory_keeps_its_linked_object_store() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (donor, record, remote) = volume.additional_clone("donor");
    let (nested, gitdir) = separate_checkout(&volume, &remote);
    let objects = gitdir.join("objects");
    std::fs::rename(&objects, gitdir.join("original-objects")).unwrap();
    symlink(donor.join(".git/objects"), &objects).unwrap();
    let entries = repository::working_tree_entries(&donor).unwrap();
    repository::evict_working_tree(&donor, &entries).unwrap();
    set_mtime(&record, Utc::now() - Duration::days(60));
    let read = || raw_git(&nested, &["show", "HEAD:fixture"]);
    assert_eq!(read(), "payload-donor");

    assert_set_aside(&volume);

    assert!(record.is_file());
    assert_eq!(std::fs::read_link(objects).unwrap(), donor.join(".git/objects"));
    assert_eq!(read(), "payload-donor");
}

#[test]
fn a_partial_clone_keeps_its_local_promisor_remote() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (donor, record, _) = volume.additional_clone("donor");
    raw_git(&donor, &["config", "uploadpack.allowFilter", "true"]);
    raw_git(&donor, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let notes = volume.root.join("work/notes");
    let url = format!("file://{}", donor.display());
    raw_git(
        &volume.root,
        &[
            "clone",
            "--no-checkout",
            "--filter=blob:none",
            &url,
            notes.to_str().unwrap(),
        ],
    );
    let blob = raw_git(&donor, &["rev-parse", "HEAD:fixture"]);
    let missing = || raw_git(&notes, &["rev-list", "--objects", "--missing=print", "HEAD"]);
    assert!(missing().contains(&format!("?{blob}")));
    assert_eq!(raw_git(&notes, &["config", "remote.origin.promisor"]), "true");
    raw_git(&notes, &["ls-remote", "origin", "HEAD"]);
    let entries = repository::working_tree_entries(&donor).unwrap();
    repository::evict_working_tree(&donor, &entries).unwrap();
    set_mtime(&record, Utc::now() - Duration::days(60));

    assert_set_aside(&volume);

    assert!(record.is_file());
    assert!(missing().contains(&format!("?{blob}")));
    assert_eq!(raw_git(&notes, &["show", "HEAD:fixture"]), "payload-donor");
}

#[test]
fn an_external_excludes_file_survives_tree_eviction() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (donor, record, _) = volume.additional_clone("donor");
    let notes = scratch(&volume, "notes");
    let excludes = donor.join("fixture");
    raw_git(&notes, &["config", "core.excludesFile", excludes.to_str().unwrap()]);
    set_mtime(&record, Utc::now() - Duration::days(60));
    let ignored = || raw_git(&notes, &["check-ignore", "payload-donor"]);
    assert_eq!(ignored(), "payload-donor");

    assert_set_aside(&volume);

    assert_eq!(std::fs::read_to_string(excludes).unwrap(), "payload-donor");
    assert_eq!(ignored(), "payload-donor");
}

/// None of these layouts is a plain standalone checkout. Both idle clones
/// stay, under either removal window.
#[test]
fn a_recorded_clone_an_unattributed_directory_depends_on_is_kept() {
    let _fork = super::super::super::tests::fork_guard();
    for form in [
        "alternates",
        "quoted alternate",
        "relative alternates",
        "chained alternates",
        "nested repository's alternates",
        "symlinked object store",
        "symlink into the clone",
        "gitfile",
        "core.worktree",
        "symlink chain through the clone",
        "directory symlink through the clone",
        "symlink leaving through the clone",
        "nested repository's core.worktree",
        "nested git directory's core.worktree",
        "symlinked objects/info",
        "linked checkout of a borrowing clone",
        "nested repository's symlinked config",
        "included config file",
    ] {
        for whole in [false, true] {
            let volume = Volume::new();
            let (donor, donor_record, _) = volume.additional_clone("donor");
            let (plain, plain_record, _) = volume.additional_clone("plain");
            let tip = raw_git(&donor, &["rev-parse", "HEAD"]);
            let borrower = scratch(&volume, "notes");
            let objects = donor.join(".git/objects");
            let borrow = |repo: &Path, from: &str| {
                std::fs::write(repo.join(".git/objects/info/alternates"), format!("{from}\n"))
                    .unwrap();
            };
            match form {
                "alternates" => borrow(&borrower, objects.to_str().unwrap()),
                "quoted alternate" => borrow(&borrower, "\"/quoted\""),
                "relative alternates" => borrow(&borrower, "../../../donor/.git/objects"),
                "chained alternates" => {
                    let (middle, record, _) = volume.additional_clone("middle");
                    set_mtime(&record, Utc::now());
                    borrow(&middle, objects.to_str().unwrap());
                    borrow(&borrower, middle.join(".git/objects").to_str().unwrap());
                }
                "nested repository's alternates" => {
                    let nested = borrower.join("vendor/lib");
                    std::fs::create_dir_all(&nested).unwrap();
                    raw_git(&nested, &["init"]);
                    borrow(&nested, objects.to_str().unwrap());
                }
                "symlinked object store" => {
                    std::fs::remove_dir_all(borrower.join(".git/objects")).unwrap();
                    symlink(&objects, borrower.join(".git/objects")).unwrap();
                }
                "symlink into the clone" => {
                    symlink(donor.join(".git/HEAD"), borrower.join("link")).unwrap();
                }
                "gitfile" => {
                    std::fs::create_dir(borrower.join("sub")).unwrap();
                    let gitfile = format!("gitdir: {}\n", donor.join(".git").display());
                    std::fs::write(borrower.join("sub/.git"), gitfile).unwrap();
                }
                "core.worktree" => {
                    raw_git(&borrower, &["config", "core.worktree", donor.to_str().unwrap()]);
                }
                "symlink chain through the clone" | "directory symlink through the clone" => {
                    let shared = volume._temp.path().join("shared");
                    std::fs::create_dir_all(&shared).unwrap();
                    std::fs::write(shared.join("document"), "shared").unwrap();
                    let (to, through) = if form.starts_with("directory") {
                        (shared.clone(), "alias/document")
                    } else {
                        (shared.join("document"), "alias")
                    };
                    symlink(to, donor.join(".git/alias")).unwrap();
                    symlink(donor.join(".git").join(through), borrower.join("link")).unwrap();
                }
                "symlink leaving through the clone" => {
                    std::fs::write(volume.root.join("work/document"), "shared").unwrap();
                    symlink("../donor/.git/../../document", borrower.join("link")).unwrap();
                }
                "nested repository's core.worktree" => {
                    let nested = borrower.join("vendor/lib");
                    std::fs::create_dir_all(&nested).unwrap();
                    raw_git(&nested, &["init"]);
                    raw_git(&nested, &["config", "core.worktree", donor.to_str().unwrap()]);
                }
                "nested git directory's core.worktree" => {
                    let nested = borrower.join("store.git");
                    raw_git(&borrower, &["init", "--bare", "store.git"]);
                    raw_git(&nested, &["config", "core.bare", "false"]);
                    raw_git(&nested, &["config", "core.worktree", "../../donor"]);
                }
                "symlinked objects/info" => {
                    let info = volume._temp.path().join("info");
                    std::fs::rename(borrower.join(".git/objects/info"), &info).unwrap();
                    symlink(&info, borrower.join(".git/objects/info")).unwrap();
                    borrow(&borrower, objects.to_str().unwrap());
                }
                "linked checkout of a borrowing clone" => {
                    let shared = volume._temp.path().join("shared");
                    let checkout = borrower.join("linked");
                    let from = donor.to_str().unwrap();
                    raw_git(&borrower, &["clone", "--shared", from, shared.to_str().unwrap()]);
                    let to = checkout.to_str().unwrap();
                    raw_git(&shared, &["worktree", "add", "--detach", to]);
                }
                "nested repository's symlinked config" => {
                    let nested = borrower.join("vendor/lib");
                    std::fs::create_dir_all(&nested).unwrap();
                    raw_git(&nested, &["init"]);
                    raw_git(&nested, &["config", "core.worktree", donor.to_str().unwrap()]);
                    let config = volume._temp.path().join("config");
                    std::fs::rename(nested.join(".git/config"), &config).unwrap();
                    symlink(&config, nested.join(".git/config")).unwrap();
                }
                "included config file" => {
                    let shared = donor.join(".git/info/shared.gitconfig");
                    std::fs::write(&shared, "[user]\n\tname = shared\n").unwrap();
                    raw_git(&borrower, &["config", "include.path", shared.to_str().unwrap()]);
                }
                _ => unreachable!(),
            }
            for (clone, record) in [(&donor, &donor_record), (&plain, &plain_record)] {
                if whole {
                    let entries = repository::working_tree_entries(clone).unwrap();
                    repository::evict_working_tree(clone, &entries).unwrap();
                }
                set_mtime(record, Utc::now() - Duration::days(60));
            }

            assert_set_aside(&volume);

            for (clone, record) in [(&donor, &donor_record), (&plain, &plain_record)] {
                assert_eq!(clone.join("fixture").is_file(), !whole, "{form}");
                assert!(record.is_file(), "{form}");
            }
            raw_git(&donor, &["cat-file", "-e", &tip]);
            assert_draft_intact(&borrower);
        }
    }
}

/// An uncertain checkout defers the whole residue sweep.
#[test]
fn abandoned_removal_residue_an_unattributed_directory_borrows_from_stays() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let work = volume.root.join("work");
    let [borrowed, unused] = [".removing-borrowed", ".removing-unused"].map(|name| {
        let residue = work.join(name);
        std::fs::create_dir_all(residue.join(".git/objects")).unwrap();
        std::fs::write(residue.join(".git/objects/payload"), "objects").unwrap();
        mark_evicted(&residue);
        residue
    });
    let borrower = scratch(&volume, "notes");
    std::fs::write(
        borrower.join(".git/objects/info/alternates"),
        format!("{}\n", borrowed.join(".git/objects").display()),
    )
    .unwrap();

    assert_set_aside(&volume);
    for residue in [borrowed, unused] {
        assert!(residue.join(".git/objects/payload").is_file());
    }
}

/// A session's own checkout under a reserved name, with no linked worktree,
/// is not residue; what an interrupted removal left is.
#[test]
fn a_checkout_under_a_reserved_name_is_not_swept_as_residue() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let checkouts = [".removing-notes", ".cloning-notes"].map(|name| scratch(&volume, name));
    let work = volume.root.join("work");
    // Loom's own, interrupted before it deleted anything but the tree.
    let (clone, _, _) = volume.additional_clone("gone");
    let entries = repository::working_tree_entries(&clone).unwrap();
    repository::evict_working_tree(&clone, &entries).unwrap();
    let marked = work.join(".removing-gone");
    std::fs::rename(&clone, &marked).unwrap();
    // Interrupted while deleting `.git`: no longer a repository.
    let partial = work.join(".removing-partial");
    std::fs::create_dir_all(partial.join(".git/objects")).unwrap();
    let stray = work.join(".removing-stray");
    std::fs::create_dir(&stray).unwrap();
    std::fs::write(stray.join("draft"), "keep").unwrap();

    let outcome = pass(&volume);

    assert_completed(&outcome);
    for checkout in &checkouts {
        assert_draft_intact(checkout);
    }
    let mut noted = outcome.unattributed.clone();
    noted.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        noted,
        [
            note("work/.cloning-notes", UNSAFE),
            note("work/.removing-notes", UNSAFE)
        ]
    );
    assert!(!marked.exists() && !partial.exists(), "{outcome:?}");
    assert_eq!(std::fs::read_to_string(stray.join("draft")).unwrap(), "keep");
}

/// A checkout under a reserved name that Git cannot list is not evidence of
/// an interrupted removal: the pass stops and keeps it.
#[test]
fn a_damaged_checkout_under_a_reserved_name_is_not_swept_as_residue() {
    let _fork = super::super::super::tests::fork_guard();
    for name in [".removing-notes", ".cloning-notes"] {
        let volume = Volume::new();
        let directory = scratch(&volume, name);
        std::fs::write(directory.join(".git/config"), "[malformed").unwrap();

        let outcome = pass(&volume);

        let error = outcome.inspection_error.as_deref().expect(name);
        assert!(error.starts_with(&format!("work/{name}: {UNSAFE}")), "{error}");
        assert_draft_intact(&directory);
    }
}

/// What a removal takes from outside the checkout is held like the checkout:
/// a worktree's administration directory and a clone's identity record.
#[test]
fn a_held_path_a_removal_would_take_from_outside_the_checkout_keeps_it() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (donor, donor_record, _) = volume.additional_clone("donor");
    let checkout = eligible(&volume, "borrowed");
    let admin = volume.repo().join(".git/worktrees/borrowed");
    let borrower = scratch(&volume, "notes");
    symlink(admin.join("HEAD"), borrower.join("head")).unwrap();
    symlink(&donor_record, borrower.join("record")).unwrap();
    let entries = repository::working_tree_entries(&donor).unwrap();
    repository::evict_working_tree(&donor, &entries).unwrap();
    set_mtime(&donor_record, Utc::now() - Duration::days(60));

    assert_set_aside(&volume);
    assert!(checkout.is_dir() && admin.join("HEAD").is_file());
    assert!(donor.is_dir() && donor_record.is_file());
    assert_eq!(std::fs::read_link(borrower.join("head")).unwrap(), admin.join("HEAD"));
    assert_eq!(std::fs::read_link(borrower.join("record")).unwrap(), donor_record);
}

/// Whole removal renames the clone to `work/.removing-<name>`, which would
/// replace an empty directory an unattributed checkout works in.
#[test]
fn a_clone_whose_removal_path_is_held_is_kept() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (donor, record, _) = volume.additional_clone("donor");
    let destination = volume.root.join("work/.removing-donor");
    std::fs::create_dir(&destination).unwrap();
    let borrower = scratch(&volume, "notes");
    let to = destination.to_str().unwrap();
    raw_git(&borrower, &["config", "core.worktree", to]);
    let entries = repository::working_tree_entries(&donor).unwrap();
    repository::evict_working_tree(&donor, &entries).unwrap();
    set_mtime(&record, Utc::now() - Duration::days(60));

    assert_set_aside(&volume);
    assert!(destination.is_dir() && donor.is_dir() && record.is_file());
}

/// A recorded clone's checkout that sits inside an unattributed directory, is
/// registered at its path, or is registered by a repository nested in it.
#[test]
fn a_checkout_an_unattributed_directory_contains_or_registers_is_kept() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let repo = volume.repo();
    let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
    ignore_locally(&repo, ".loom/worktrees/");

    // Registered by the primary clone at a path a session then reused.
    let reused = volume.root.join("work/reused");
    raw_git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            reused.to_str().unwrap(),
            &tip,
        ],
    );
    std::fs::remove_dir_all(&reused).unwrap();
    scratch(&volume, "reused");

    let outer = scratch(&volume, "notes");
    let inside = outer.join("review");
    raw_git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            inside.to_str().unwrap(),
            &tip,
        ],
    );
    write_review_marker(&inside, 99);

    let nested = outer.join("vendor/lib");
    std::fs::create_dir_all(&nested).unwrap();
    raw_git(&nested, &["init", "-b", "main"]);
    configure(&nested);
    raw_git(&nested, &["commit", "--allow-empty", "-m", "nested"]);
    let parent = eligible(&volume, "parent");
    let child = parent.join(".loom/worktrees/draft");
    raw_git(
        &nested,
        &[
            "worktree",
            "add",
            "--lock",
            "--detach",
            child.to_str().unwrap(),
        ],
    );
    let registrations = raw_git(&nested, &["worktree", "list", "--porcelain", "-z"]);

    assert_set_aside(&volume);

    assert!(inside.is_dir() && parent.is_dir() && child.is_dir());
    assert_draft_intact(&reused);
    assert_eq!(raw_git(&nested, &["worktree", "list", "--porcelain", "-z"]), registrations);
}

#[test]
fn a_spent_budget_stops_the_check_before_any_removal() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let directory = scratch(&volume, "notes");
    let control = eligible(&volume, "finished");
    let stale = stale_scratch(&volume.root);
    let outcome = seat_reclaim_with(
        &volume.root,
        &args(0, 0),
        &|_, _, _, _| panic!("unexpected branch lookup"),
        &|_, _, _, _| panic!("unexpected PR lookup"),
        Utc::now(),
        &Budget::parse(Some("0")),
    )
    .unwrap();
    assert!(outcome.budget_exhausted, "{outcome:?}");
    assert!(outcome.removed.is_empty() && control.is_dir() && stale.is_file());
    assert_draft_intact(&directory);
}

/// An unreadable repository or registration still stops inspection.
#[test]
fn a_directory_whose_holdings_cannot_be_listed_stops_the_pass() {
    let _fork = super::super::super::tests::fork_guard();
    for damage in [
        "no HEAD",
        "unreadable registration",
        "symlinked .git",
        "symlinked directory",
    ] {
        let volume = Volume::new();
        let directory = scratch(&volume, "notes");
        let elsewhere = volume._temp.path().join("elsewhere");
        match damage {
            "no HEAD" => std::fs::remove_file(directory.join(".git/HEAD")).unwrap(),
            "unreadable registration" => {
                raw_git(&directory, &["commit", "--allow-empty", "-m", "scratch"]);
                let checkout = elsewhere.to_str().unwrap();
                raw_git(&directory, &["worktree", "add", "--detach", checkout]);
                std::fs::write(directory.join(".git/worktrees/elsewhere/gitdir"), "").unwrap();
            }
            "symlinked .git" => {
                std::fs::rename(directory.join(".git"), &elsewhere).unwrap();
                symlink(&elsewhere, directory.join(".git")).unwrap();
            }
            "symlinked directory" => {
                std::fs::rename(&directory, &elsewhere).unwrap();
                symlink(&elsewhere, &directory).unwrap();
            }
            _ => unreachable!(),
        }
        let control = eligible(&volume, "finished");

        let outcome = pass(&volume);

        let error = outcome.inspection_error.as_deref().expect(damage);
        assert!(error.starts_with(&format!("work/notes: {MISSING}")), "{damage}: {error}");
        assert_eq!(outcome.worktrees_scanned, 0, "{damage}: {outcome:?}");
        assert!(outcome.unattributed.is_empty(), "{damage}");
        assert!(control.is_dir(), "{damage}");
        assert_draft_intact(&directory);
    }
}
