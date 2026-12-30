//! Idle Cargo output in a checkout's own `target/` (#17678).
//!
//! One path per checkout, `<checkout root>/target`, and only what Cargo
//! generates inside it. The rule that keeps this safe is Git's own answer:
//! `target/` is ignored as a whole and nothing under it is tracked or
//! reported. Removing part of it then changes nothing `git status` prints, so
//! no later pass can take a dirty checkout for a clean one. Every question
//! that cannot be answered keeps the folder.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::{
    gitfile_owner, read_small_regular, relative, Budget, Phase, Progress, RemovedItem,
    SeatReclaimOutcome, VolumeInventory, MARKER_READ_LIMIT,
};
use crate::proc_exec::{run_bounded, Completion};
use crate::worktree_activity::{probe_worktree_activity, resolve_activity_window, ActivityProbe};

/// [`IdleRule::in_use`] in production. Seats are Linux containers; the other
/// one only lets this build elsewhere.
#[cfg(target_os = "linux")]
pub(super) use crate::scratch_root_reaper::directory_in_use_in_namespace as target_in_use;
#[cfg(not(target_os = "linux"))]
pub(super) use crate::target_orphan_reclaim::production_open_handles as target_in_use;

/// The start of the `CACHEDIR.TAG` Cargo writes. The first line alone is
/// shared by every tool that follows the cache-directory convention.
const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
                         # This file is a cache directory tag created by cargo.\n";

/// What Cargo and its build scripts generate in a profile folder.
/// `.fingerprint` goes first: without it Cargo rebuilds, whatever else an
/// interrupted removal left behind.
const GENERATED: [&str; 4] = [".fingerprint", "build", "deps", "incremental"];

/// The longest one Git question may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// What decides whether a target is idle, and how long the pass may look.
pub(super) struct IdleRule<'a> {
    pub max_age_secs: i64,
    pub now: DateTime<Utc>,
    pub budget: &'a Budget,
    /// Whether a process uses the directory; `None` when that is unknown.
    pub in_use: &'a dyn Fn(&Path) -> Option<bool>,
}

/// Free the generated folders of every idle checkout's `target/`. `surviving`
/// holds each checkout still registered on the volume, with its ancestors.
pub(super) fn free_idle_targets(
    root: &Path,
    volume: &VolumeInventory,
    surviving: &BTreeSet<PathBuf>,
    rule: &IdleRule<'_>,
    progress: &mut Progress,
    outcome: &mut SeatReclaimOutcome,
) {
    // A stale gitdir back-pointer can name a locked checkout through an
    // unlocked row. Resolve every row before acting on any of them. Only a
    // single unlocked registration can vouch for a directory.
    let mut registrations = BTreeMap::new();
    for (clone, entry) in volume
        .clones
        .iter()
        .flat_map(|clone| clone.entries.iter().map(move |entry| (clone, entry)))
    {
        if rule.budget.exhausted() {
            outcome.budget_exhausted = true;
            return;
        }
        let Ok(checkout) = entry.path.canonicalize() else {
            continue;
        };
        if checkout.starts_with(root) {
            // A bare owner's row for this same checkout is a second registration.
            let eligible = !entry.locked && !volume.bare_registrations.contains(&checkout);
            registrations
                .entry(checkout)
                .and_modify(|owner| *owner = None)
                .or_insert(eligible.then_some(clone));
        }
    }
    for (checkout, owner) in registrations {
        if !progress.unit(Phase::Targets, root, &checkout) {
            continue;
        }
        if rule.budget.exhausted() {
            outcome.budget_exhausted = true;
            return;
        }
        let target = checkout.join("target");
        if !is_real_dir(&target) {
            continue;
        }
        let folders = generated_folders(&target);
        if folders.is_empty() {
            continue;
        }
        let rel = relative(root, &target);
        outcome.scratch_scanned += 1;
        let kept = match owner {
            None => Some("checkout registration locked or ambiguous".to_owned()),
            Some(clone)
                if checkout != clone.path
                    && gitfile_owner(&checkout, &volume.clones)
                        .is_none_or(|owner| owner.path != clone.path) =>
            {
                Some("checkout registration cannot be verified".to_owned())
            }
            _ if surviving.contains(&target) => Some("contains a registered worktree".to_owned()),
            _ => keep_reason(&checkout, rule),
        };
        if rule.budget.stops(outcome) {
            return;
        }
        if let Some(reason) = kept {
            log::debug!("seat_reclaim: kept {rel}: {reason}");
            outcome
                .trees_preserved
                .push(format!("build output kept, {reason} ({rel})"));
            continue;
        }
        let (mut freed, mut any) = (0, false);
        for folder in folders {
            if rule.budget.exhausted() {
                outcome.budget_exhausted = true;
                break;
            }
            let bytes = match freed_bytes(&folder) {
                Ok(bytes) => bytes,
                Err(error) => {
                    outcome
                        .trees_preserved
                        .push(format!("build output kept, cannot measure folder: {error} ({rel})"));
                    break;
                }
            };
            #[cfg(test)]
            super::tests::removal_measured(rule.budget);
            // Measuring can itself consume the remaining turn.
            if rule.budget.exhausted() {
                outcome.budget_exhausted = true;
                break;
            }
            if let Err(error) = std::fs::remove_dir_all(&folder) {
                outcome
                    .trees_preserved
                    .push(format!("build output not removed, {error} ({rel})"));
                outcome.cleanup_error.get_or_insert_with(|| {
                    format!("failed to remove Cargo output ({rel}): {error}")
                });
                break;
            }
            freed += bytes;
            any = true;
        }
        if any {
            outcome.scratch_removed += 1;
            outcome.scratch_bytes += freed;
            outcome.bytes += freed;
            outcome.removed.push(RemovedItem {
                kind: "target".into(),
                path: rel,
                branch: None,
                tip: None,
                bytes: Some(freed),
            });
        }
        // Keep the retry position on this target in a bounded turn. A
        // periodic pass can continue through other independent targets.
        if outcome.budget_exhausted || (rule.budget.0.is_some() && outcome.cleanup_error.is_some())
        {
            return;
        }
    }
}

/// Why the generated folders in `<checkout>/target` must stay, or `None` when
/// every rule holds. The cheap questions come first.
fn keep_reason(checkout: &Path, rule: &IdleRule<'_>) -> Option<String> {
    let target = checkout.join("target");
    if !has_cargo_tag(&target) {
        return Some("no CACHEDIR.TAG written by Cargo".into());
    }
    if probe_worktree_activity(checkout, rule.now.into(), resolve_activity_window())
        != ActivityProbe::Idle
    {
        return Some("checkout in use".into());
    }
    match target_is_old(&target, rule) {
        Ok(true) => {}
        Ok(false) => return Some("used recently".into()),
        Err(error) => return Some(format!("age scan incomplete: {error}")),
    }
    if let Err(reason) = git_ignores_target(checkout, rule.budget) {
        return Some(reason);
    }
    match crate::generated_artifact::build_tree::nested_repository(checkout, "target") {
        Ok(None) => {}
        Ok(Some(found)) => return Some(format!("holds a Git repository: {found}")),
        Err(error) => return Some(error),
    }
    match (rule.in_use)(&target) {
        Some(false) => None,
        Some(true) => Some("a process uses it".into()),
        None => Some("a process using it cannot be ruled out".into()),
    }
}

/// Unlike the best-effort scratch size estimate, this gate needs an age
/// for every entry. Keep only one directory open and never follow links.
fn target_is_old(target: &Path, rule: &IdleRule<'_>) -> std::io::Result<bool> {
    let mut newest = std::fs::symlink_metadata(target)?.modified()?;
    let mut dirs = vec![target.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            newest = newest.max(meta.modified()?);
            if meta.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    let now = std::time::SystemTime::from(rule.now);
    let floor = Duration::from_secs(rule.max_age_secs.max(0) as u64);
    Ok(now.duration_since(newest).is_ok_and(|age| age >= floor))
}

/// `Ok` only when Git, run in `checkout`, reports that directory as its top
/// level, ignores `target/` as a whole, and neither tracks nor reports
/// anything there.
fn git_ignores_target(checkout: &Path, budget: &Budget) -> Result<(), String> {
    let mut top = git(checkout, &["rev-parse", "--show-toplevel"], budget)?;
    top.pop_if(|byte| *byte == b'\n');
    if Path::new(&OsString::from_vec(top)) != checkout {
        return Err("Git resolves the checkout to another directory".into());
    }
    // Git reads a missing index as an empty one, which tracks nothing.
    let mut index = git(checkout, &["rev-parse", "--git-path", "index"], budget)?;
    index.pop_if(|byte| *byte == b'\n');
    if !checkout.join(OsString::from_vec(index)).is_file() {
        return Err("the checkout has no index".into());
    }
    // The index and HEAD are asked apart: either can lack an entry the other
    // holds, and a gitlink is in both even when its own `.git` is gone.
    for args in [
        &["ls-files", "--stage", "-z", "--", "target"][..],
        &["ls-tree", "-z", "HEAD", "--", "target"][..],
    ] {
        if !git(checkout, args, budget)?.is_empty() {
            return Err("tracked by Git".into());
        }
    }
    let status = [
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignored=matching",
        "--",
        "target",
    ];
    // One entry for the folder itself. A pattern that ignores only what is
    // inside, or an exception to it, lists the contents instead.
    if git(checkout, &status, budget)? != b"!! target/\0" {
        return Err("not ignored by Git as a whole".into());
    }
    Ok(())
}

/// One read-only Git question, without the caller's `GIT_*` settings: any of
/// them could point Git at another repository, index or pathspec syntax.
fn git(checkout: &Path, args: &[&str], budget: &Budget) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    command
        .arg("-C")
        .arg(checkout)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    let timeout = budget.0.map_or(GIT_TIMEOUT, |deadline| {
        GIT_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()))
    });
    match run_bounded(command, timeout) {
        // Even a successful status can fall back to a lower-priority
        // exclude rule when Git cannot read .gitignore.
        Ok(Completion::Exited(output)) if output.status.success() => {
            if !output.stderr.is_empty() {
                return Err(format!("git {} reported a diagnostic", args[0]));
            }
            Ok(output.stdout)
        }
        _ => Err(format!("git {} gave no answer", args[0])),
    }
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn has_cargo_tag(dir: &Path) -> bool {
    read_small_regular(&dir.join("CACHEDIR.TAG"), MARKER_READ_LIMIT)
        .is_some_and(|text| text.starts_with(CARGO_TAG))
}

/// The generated folders that exist under `target/debug` and `target/release`.
fn generated_folders(target: &Path) -> Vec<PathBuf> {
    ["debug", "release"]
        .map(|profile| target.join(profile))
        .into_iter()
        .filter(|profile| is_real_dir(profile))
        .flat_map(|profile| GENERATED.map(|name| profile.join(name)))
        .filter(|folder| is_real_dir(folder))
        .collect()
}

/// The bytes removing `folder` frees. Cargo hard-links finished binaries out
/// of `deps`, and a file with a link elsewhere keeps its space.
fn freed_bytes(folder: &Path) -> std::io::Result<u64> {
    let (mut bytes, mut links) = (0, HashMap::new());
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                stack.push(entry.path());
                continue;
            }
            let seen = links.entry((metadata.dev(), metadata.ino())).or_insert(0);
            *seen += 1;
            if *seen == metadata.nlink() {
                bytes += metadata.len();
            }
        }
    }
    Ok(bytes)
}
