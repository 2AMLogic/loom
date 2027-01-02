//! What the checkouts a pass keeps hold on disk, by keep reason (#18062), so
//! the next fix can be chosen by size.
//!
//! Sizing runs after every removal and fetch, inside what is left of the
//! pass's time. A checkout it did not finish reading is unsized: unknown,
//! never zero.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::deferred::time_left;
use super::{Budget, CheckoutNote, SeatReclaimOutcome, REMOVAL_FAILED};

/// The longest one seat's sizing may take: it reads every directory of every
/// kept checkout, on a disk the walk already keeps busy (#17497).
const SIZING_LIMIT: Duration = Duration::from_secs(90);

/// How many directory entries are read between looks at the clock.
const ENTRIES_PER_CLOCK_READ: usize = 512;

/// What the checkouts kept for one reason hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeptHeld {
    pub worktrees: usize,
    /// The bytes of those that were sized.
    pub bytes: u64,
    /// Those that were not, and so are missing from `bytes`.
    pub unsized_worktrees: usize,
}

/// Size each kept checkout under the volume `root` until `until`, `budget` or
/// [`SIZING_LIMIT`] is spent. A kept checkout inside another is counted once,
/// as itself. Registrations already name canonical paths. Charge only the
/// first note for each path, leaving every diagnostic in the report.
pub(super) fn measure(root: &Path, notes: &mut [CheckoutNote], budget: &Budget, until: Instant) {
    let started = Instant::now();
    let Some(allowed) = time_left(budget, until, SIZING_LIMIT) else {
        return;
    };
    let deadline = started + allowed;
    let expired = || Instant::now() >= deadline;
    let mut directories = BTreeMap::new();
    for (index, note) in notes.iter().enumerate() {
        if expired() {
            return;
        }
        directories.entry(root.join(&note.path)).or_insert(index);
    }
    for (path, &index) in &directories {
        if expired() {
            break;
        }
        // Only a directory the volume holds under that very name: an outside
        // checkout's label and a symlink are not sized.
        if path.starts_with(root) && path.canonicalize().ok().as_ref() == Some(path) {
            notes[index].bytes = size_within(path, &directories, expired);
        }
    }
}

/// The bytes of the files under `path`, symlinks not followed and the other
/// `kept` directories left out; `None` if any of it could not be read or
/// the deadline passed first.
fn size_within(
    path: &Path,
    kept: &BTreeMap<PathBuf, usize>,
    expired: impl Fn() -> bool,
) -> Option<u64> {
    // Paths, not open directories: a build tree can hold more siblings than
    // the process may have files open.
    let mut pending = vec![path.to_path_buf()];
    let mut total = 0u64;
    let mut read = 0usize;
    while let Some(directory) = pending.pop() {
        // Empty directories never advance the entry counter.
        if expired() {
            return None;
        }
        for entry in std::fs::read_dir(directory).ok()? {
            read += 1;
            if read.is_multiple_of(ENTRIES_PER_CLOCK_READ) && expired() {
                return None;
            }
            let entry = entry.ok()?;
            let metadata = entry.metadata().ok()?;
            if !metadata.is_dir() {
                total = total.saturating_add(metadata.len());
            } else {
                let directory = entry.path();
                if !kept.contains_key(&directory) {
                    pending.push(directory);
                }
            }
        }
    }
    (!expired()).then_some(total)
}

/// The reason a checkout is counted under: its wording without the path or error
/// that would give every checkout a group of its own.
fn group(reason: &str) -> &str {
    [
        "contains a nested Git repository",
        "nested Git repository check incomplete",
        "worktree metadata unreadable",
    ]
    .into_iter()
    .find(|prefix| reason.starts_with(prefix))
    .unwrap_or(reason)
}

/// Count each path once per seat, even if several registrations named it.
/// Images predating checkout records have only reasons, each unsized.
#[must_use]
pub fn kept_by_reason<'a>(
    seats: impl IntoIterator<Item = &'a SeatReclaimOutcome>,
) -> BTreeMap<String, KeptHeld> {
    let mut held: BTreeMap<String, KeptHeld> = BTreeMap::new();
    let mut record = |reason: &str, bytes| {
        let total = held.entry(group(reason).to_owned()).or_default();
        total.worktrees += 1;
        match bytes {
            Some(bytes) => total.bytes = total.bytes.saturating_add(bytes),
            None => total.unsized_worktrees += 1,
        }
    };
    for seat in seats {
        if seat.checkouts.is_empty() {
            for reason in &seat.preserved {
                record(reason, None);
            }
        }
        let mut seen = BTreeSet::new();
        for note in &seat.checkouts {
            if seen.insert(&note.path) {
                let reason = if note.disposition == REMOVAL_FAILED {
                    "removal failed"
                } else {
                    &note.reason
                };
                record(reason, note.bytes);
            }
        }
    }
    held
}

#[test]
fn queued_empty_directories_observe_the_deadline_without_yielding_entries() {
    let root = tempfile::tempdir().unwrap();
    for index in 0..8 {
        std::fs::create_dir(root.path().join(index.to_string())).unwrap();
    }
    // Fewer than ENTRIES_PER_CLOCK_READ entries. Time runs out after the
    // root and one empty child, with seven empty directories still queued.
    let checks = std::cell::Cell::new(0);
    let expired = || {
        checks.set(checks.get() + 1);
        checks.get() > 2
    };
    assert_eq!(size_within(root.path(), &BTreeMap::new(), expired), None);
    assert_eq!(checks.get(), 3);
}

/// [`kept_by_reason`] as one log line, the largest holdings first.
#[must_use]
pub fn describe_kept(held: &BTreeMap<String, KeptHeld>) -> String {
    let mut rows: Vec<_> = held.iter().collect();
    rows.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then_with(|| a.0.cmp(b.0)));
    rows.into_iter()
        .map(|(reason, total)| {
            let sized = total.worktrees - total.unsized_worktrees;
            let size = match (sized, total.unsized_worktrees) {
                (0, _) => "unsized".to_owned(),
                (_, 0) => crate::fs_util::human_size(total.bytes),
                (_, missing) => {
                    format!("{} + {missing} unsized", crate::fs_util::human_size(total.bytes))
                }
            };
            format!("{reason:?}: {} worktree(s), {size}", total.worktrees)
        })
        .collect::<Vec<_>>()
        .join("; ")
}
