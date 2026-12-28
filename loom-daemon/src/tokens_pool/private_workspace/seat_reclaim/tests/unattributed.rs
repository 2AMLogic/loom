//! A checkout under `work/` without an identity record is left in place, and
//! the rest of the seat is still reclaimed (#17848).

use super::*;

const DAY: i64 = 24 * 3600;

/// One pass with every window open and every PR merged long ago.
fn pass(volume: &Volume) -> SeatReclaimOutcome {
    seat_reclaim(
        &volume.root,
        &args_with_windows(DAY, DAY, DAY, 0),
        &merged_long_ago,
        &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
        Utc::now(),
    )
    .unwrap()
}

/// A finished review checkout in the primary clone: what one unrecorded
/// directory used to keep on disk.
fn finished_checkout(volume: &Volume) -> PathBuf {
    let repo = volume.repo();
    let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
    ignore_locally(&repo, ".loom/worktrees/");
    detached_review_checkout(&repo, "finished", &tip, 100)
}

fn kept(outcome: &SeatReclaimOutcome, path: &str) -> bool {
    outcome
        .checkouts
        .iter()
        .any(|note| note.path == path && note.disposition == PRESERVED)
}

/// The shapes found on the fleet's hosts on 2026-12-28, each of which stopped
/// its seat: a borrowed object store, a shallow copy, a sibling as `origin`,
/// a nested repository in an empty one, and a linked worktree beside it.
#[test]
fn the_checkouts_sessions_leave_behind_do_not_stop_the_seat() {
    let _fork = super::super::super::tests::fork_guard();
    for shape in ["borrowed", "shallow", "sibling", "nested", "worktree"] {
        let volume = Volume::new();
        let (donor, _, _) = volume.additional_clone("donor");
        let work = volume.root.join("work");
        let left = work.join("ee-review.AQpCob");
        let (from, to) = (donor.to_str().unwrap(), left.to_str().unwrap());
        match shape {
            "borrowed" => raw_git(&work, &["clone", "-q", "--shared", from, to]),
            "shallow" => {
                raw_git(&work, &["clone", "-q", "--depth=1", &format!("file://{from}"), to])
            }
            "nested" => {
                raw_git(&work, &["init", "-q", to]);
                raw_git(&work, &["clone", "-q", from, left.join("tier").to_str().unwrap()])
            }
            _ => raw_git(&work, &["clone", "-q", from, to]),
        };
        let beside = work.join("ee-review-pr-9");
        if shape == "worktree" {
            raw_git(&left, &["worktree", "add", "--detach", beside.to_str().unwrap()]);
            std::fs::write(beside.join("draft"), "unpublished").unwrap();
        }
        std::fs::write(left.join("draft"), "unpublished").unwrap();
        let finished = finished_checkout(&volume);

        let outcome = pass(&volume);

        assert!(!outcome.inspection_incomplete(), "{shape}: {outcome:?}");
        assert_eq!(outcome.worktrees_removed, 1, "{shape}: {outcome:?}");
        assert!(!finished.exists(), "{shape}");
        assert!(kept(&outcome, "work/ee-review.AQpCob"), "{shape}: {outcome:?}");
        assert!(left.join("draft").is_file(), "{shape}");
        if shape == "worktree" {
            assert!(kept(&outcome, "work/ee-review-pr-9"), "{outcome:?}");
            assert!(beside.join("draft").is_file());
        }
    }
}

/// A clone an unrecorded checkout borrows from loses its working tree, never
/// its objects. Once the checkout is gone the clone is removed as usual.
#[test]
fn no_clone_is_removed_whole_while_an_unrecorded_checkout_may_borrow_from_it() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (donor, record, _) = volume.additional_clone("donor");
    let work = volume.root.join("work");
    let left = work.join("notes");
    raw_git(
        &work,
        &[
            "clone",
            "-q",
            "--shared",
            donor.to_str().unwrap(),
            left.to_str().unwrap(),
        ],
    );
    let residue = work.join(".removing-old");
    std::fs::create_dir(&residue).unwrap();
    std::fs::write(residue.join("object"), "may be borrowed").unwrap();
    set_mtime(&record, Utc::now() - Duration::days(40));

    let first = pass(&volume);
    assert_eq!(first.trees_removed, 1, "{first:?}");
    let second = pass(&volume);
    assert_eq!((second.clones_scanned, second.clones_removed), (0, 0), "{second:?}");
    assert!(!second.inspection_incomplete(), "{second:?}");
    assert!(record.is_file() && residue.join("object").is_file());
    assert_eq!(raw_git(&left, &["show", "HEAD:fixture"]), "payload-donor");

    std::fs::remove_dir_all(&left).unwrap();
    let third = pass(&volume);
    assert_eq!(third.clones_removed, 1, "{third:?}");
    assert!(!donor.exists() && !residue.exists());
}

/// What an unrecorded checkout owns must be known. One Git cannot list, one
/// with a registration Git leaves out, or one that works on another directory
/// stops the pass before any worktree is removed.
#[test]
fn an_unrecorded_checkout_that_cannot_be_read_still_stops_the_pass() {
    let _fork = super::super::super::tests::fork_guard();
    for damage in ["head", "registration", "elsewhere"] {
        let volume = Volume::new();
        let (donor, _, _) = volume.additional_clone("donor");
        let left = volume.root.join("work/notes");
        raw_git(
            &volume.root,
            &[
                "clone",
                "-q",
                donor.to_str().unwrap(),
                left.to_str().unwrap(),
            ],
        );
        match damage {
            "head" => std::fs::remove_file(left.join(".git/HEAD")).unwrap(),
            "registration" => std::fs::create_dir_all(left.join(".git/worktrees/lost")).unwrap(),
            _ => {
                raw_git(&left, &["config", "core.worktree", donor.to_str().unwrap()]);
            }
        }
        let finished = finished_checkout(&volume);

        let outcome = pass(&volume);

        let error = outcome.inspection_error.as_deref().unwrap_or_default();
        assert!(
            error.starts_with("work/notes: clone identity record missing: "),
            "{damage}: {outcome:?}"
        );
        assert_eq!(outcome.worktrees_removed, 0, "{damage}");
        assert!(finished.is_dir() && left.is_dir(), "{damage}");
    }
}

/// Git's listing is read as text, so a name that is not UTF-8 leaves what the
/// checkout registers unknown, and the pass stops as it does for damage.
/// Linux only: APFS refuses such a name.
#[cfg(target_os = "linux")]
#[test]
fn an_unrecorded_checkout_whose_name_is_not_utf8_still_stops_the_pass() {
    use std::os::unix::ffi::OsStringExt;

    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (other, record, _) = volume.additional_clone("other");
    std::fs::remove_file(record).unwrap();
    let name = std::ffi::OsString::from_vec(b"review-\xff".to_vec());
    let left = volume.root.join("work").join(name);
    std::fs::rename(other, &left).unwrap();
    let finished = finished_checkout(&volume);

    let outcome = pass(&volume);

    let error = outcome.inspection_error.as_deref().unwrap_or_default();
    assert!(error.contains("invalid utf-8"), "{outcome:?}");
    assert_eq!(outcome.worktrees_removed, 0);
    assert!(finished.is_dir() && left.is_dir());
}
