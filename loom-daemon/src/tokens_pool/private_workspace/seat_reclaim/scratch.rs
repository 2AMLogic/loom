//! Idle step scratch under `work/`, `pytest-of-<user>` trees under
//! `{cache,work,/tmp}`, and `uv` cache pruning inside an idle seat (#17445).
//!
//! Every removal path here runs after [`super::volume_inventory`] has
//! enumerated the seat's recorded clones, unattributed checkouts (#17848), and
//! bare repositories, and fails closed on any unanswered question:
//!
//! - **Step scratch** (`cache/<step>`, top-level `<step>` / `*-tmp`, and
//!   `work/<role>-<n>.<rand>`): must not overlap any registered checkout, must
//!   hold no Git metadata anywhere in its tree, and every descendant must be
//!   readable and past the scratch age floor (future mtimes count as fresh
//!   even at a zero floor). Under the shared `work/` directory, only real
//!   directories naming a known Loom role and a 6- or 8-character alphanumeric
//!   `mktemp`/step suffix containing at least one ASCII letter qualify, so
//!   ordinary files, versioned directories (`bash-5.2`) and clones stay.
//! - **`pytest-of-<user>` trees** (under `cache/`, `work/` and `/tmp`, up to
//!   depth 3): must not sit inside or contain a registered checkout, must have
//!   pytest's own numbered-run layout at the top level, and every descendant
//!   must be past the age floor. Standalone fixture `.git` directories inside
//!   runs go with the tree, while gitfiles, shared administration directories,
//!   bare repositories, unreadable repositories, and `.git` directories
//!   serving a checkout outside the directory (`core.worktree` or
//!   `--separate-git-dir`) keep the enclosing pytest tree intact. Bytes freed
//!   on `/tmp` are recorded in `tmp_pytest_bytes`, never in `bytes`, so a
//!   tmpfs-only cleanup never reports seat-volume disk relief.
//! - **`uv` cache pruning** (`cache/uv`): runs `uv cache prune --offline
//!   --cache-dir <cache/uv>` under a bounded timeout and non-interactive
//!   environment only when `uv` resolves to an executable, `cache/` and
//!   `cache/uv` are real non-checkout directories carrying a valid regular
//!   `CACHEDIR.TAG`, `.lock` is not held by another process, every top-level
//!   entry belongs to a known `uv` cache file or versioned `uv` bucket family,
//!   and no unexpected Git repository sits inside the cache. Missing `uv`,
//!   missing `cache/uv`, contention, or a non-zero exit is a quiet no-op.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};

use super::{
    is_step_scratch_name, is_tmp_step_name, read_small_regular, relative, Budget, Phase, Progress,
    RemovedItem, SeatReclaimOutcome, MARKER_READ_LIMIT,
};
use crate::proc_exec::{run_bounded, Completion};
use crate::step_role::StepRole;

/// Prefix of pytest's per-user scratch root (`pytest-of-<user>/`).
const PYTEST_ROOT_PREFIX: &str = "pytest-of-";

/// Deepest below a scan root a `pytest-of-<user>` tree is searched for:
/// `cache/<step>/tmp.xxxx/pytest-of-loom` is depth 3.
const PYTEST_DISCOVERY_MAX_DEPTH: usize = 3;

/// Directory entries pytest discovery visits before stopping (unvisited trees
/// stay, the safe direction).
const PYTEST_DISCOVERY_MAX_ENTRIES: usize = 50_000;

/// Directories pytest discovery never descends into: Git metadata, fixed-name
/// dependency trees, and Loom/agent state under `work/`.
const PYTEST_DISCOVERY_SKIP: &[&str] = &[
    ".git",
    ".loom",
    ".identity",
    ".claude",
    "node_modules",
    ".venv",
];

/// Standard cache-directory tag first line (`https://bford.info/cachedir/`).
const CACHE_TAG_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// Maximum wall time for one `uv cache prune` subprocess.
const UV_PRUNE_TIMEOUT: Duration = Duration::from_secs(180);

/// Maximum wall time for one read-only Git ownership check.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Entries of a `.git` directory that hold no objects, commits, or index.
/// Tests often create a stand-in `.git` with only `HEAD`/`config`.
const GIT_STAND_IN: &[&str] = &["HEAD", "config", "description", "hooks", "info"];

/// Known Loom role prefixes that produce `<role>-<n>.<rand>` scratch
/// directories. Requires an explicit role match so package directories such as
/// `bash-5.2` in `work/` never match.
const WORK_STEP_ROLES: &[&str] = &[
    "architect",
    "auditor",
    "builder",
    "champion",
    "curator",
    "doctor",
    "driver",
    "guide",
    "hermit",
    "judge",
    "loom",
    "step",
    "sweep_lifecycle",
];

/// Top-level regular files `uv` itself writes at the root of its cache.
const UV_ROOT_FILES: &[&str] = &[".lock", ".gitignore", "CACHEDIR.TAG", ".uv_cache"];

/// Known `uv` cache bucket families (`crates/uv-cache`), matched as
/// `<family>-v<digits>`. `uv cache prune` removes top-level directories it
/// does not recognize as current buckets, so an unknown top-level directory
/// (such as `draft-v1/` or `git-versions-v1/`) must disqualify pruning.
const UV_CACHE_BUCKETS: &[&str] = &[
    "archive",
    "binaries",
    "builds",
    "built-wheels",
    "environments",
    "files",
    "flat-index",
    "git",
    "interpreter",
    "osv",
    "python",
    "sdists",
    "simple",
    "wheels",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScratchKind {
    Step,
    Pytest,
}

/// Whether `path` itself is a real directory, without following a symlink.
pub(super) fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Look up `name` inside `dir` without following `name` if it is a symlink.
/// Uses the filesystem's own path resolution so case-insensitive mounts match
/// alternate spellings such as `.GiT` the same way Git does.
fn resolve_name(dir: &Path, name: &str) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(dir.join(name)) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether `dir` carries bare-repository metadata (`objects` + `refs`, or
/// `HEAD` beside `objects`, `refs` or `commondir`).
fn dir_has_bare_git_metadata(dir: &Path) -> io::Result<bool> {
    let head = resolve_name(dir, "HEAD")?;
    let objects = resolve_name(dir, "objects")?;
    let refs = resolve_name(dir, "refs")?;
    let commondir = resolve_name(dir, "commondir")?;
    if objects.as_ref().is_some_and(fs::Metadata::is_dir)
        && refs.as_ref().is_some_and(fs::Metadata::is_dir)
    {
        return Ok(true);
    }
    Ok(head.is_some() && (objects.is_some() || refs.is_some() || commondir.is_some()))
}

/// True only when `dir` is readable and carries neither `.git` nor bare Git
/// metadata. Any I/O error fails closed (`false`).
pub(super) fn git_metadata_absent(dir: &Path) -> bool {
    resolve_name(dir, ".git").is_ok_and(|dot_git| {
        dot_git.is_none() && matches!(dir_has_bare_git_metadata(dir), Ok(false))
    })
}

/// Whether `dir` (`root` or one of its immediate children) is a real directory
/// outside any enclosing checkout at `root` or `dir`.
fn scannable(root: &Path, dir: &Path) -> bool {
    real_dir(dir) && git_metadata_absent(root) && git_metadata_absent(dir)
}

fn overlaps_checkout(path: &Path, protected: &[PathBuf]) -> bool {
    protected
        .iter()
        .any(|checkout| path.starts_with(checkout) || checkout.starts_with(path))
}

/// Whether `name` matches `<known-role>-<issue>.<6-or-8-alnum-with-letter>`,
/// the `mktemp`/step scratch shape observed under `/workspace/work/`.
pub(super) fn is_work_step_name(name: &str) -> bool {
    let Some((role, rest)) = name.split_once('-') else {
        return false;
    };
    let Some((issue, suffix)) = rest.split_once('.') else {
        return false;
    };
    let known_role = WORK_STEP_ROLES.contains(&role)
        || StepRole::ALL.iter().any(|step| step.role_name() == role);
    known_role
        && !issue.is_empty()
        && issue.bytes().all(|b| b.is_ascii_digit())
        && matches!(suffix.len(), 6 | 8)
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        && suffix.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Compare full timestamps without truncating to whole seconds so a subsecond
/// future write stays fresh even when `max_age_secs` is `0`.
fn past_age_floor(meta: &fs::Metadata, max_age_secs: i64, now: DateTime<Utc>) -> bool {
    let now = SystemTime::from(now);
    let floor = Duration::from_secs(max_age_secs.max(0) as u64);
    meta.modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age >= floor)
}

/// Run a read-only Git query in `dir` with all inherited `GIT_*` settings
/// stripped, bounded by the remaining maintenance budget, and rejecting any
/// diagnostic on stderr.
fn clean_git(dir: &Path, args: &[&str], budget: &Budget) -> Result<Vec<u8>, ()> {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    command
        .arg("-C")
        .arg(dir)
        .arg("--literal-pathspecs")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    match run_bounded(command, budget.cap(GIT_TIMEOUT)) {
        Ok(Completion::Exited(output)) if output.status.success() && output.stderr.is_empty() => {
            Ok(output.stdout)
        }
        _ => Err(()),
    }
}

/// Whether the real `.git` directory inside `dir` belongs solely to `dir`
/// (never a shared worktree owner, never `core.worktree` pointing elsewhere,
/// and never a `--separate-git-dir` object store whose tracked files live in
/// an external checkout).
fn is_standalone_git_dir(dir: &Path, git_dir: &Path, budget: &Budget) -> bool {
    for shared in ["commondir", "worktrees"] {
        match fs::symlink_metadata(git_dir.join(shared)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return false,
        }
    }
    let stand_in = fs::read_dir(git_dir).is_ok_and(|mut entries| {
        entries.all(|entry| {
            entry.is_ok_and(|entry| {
                GIT_STAND_IN
                    .iter()
                    .any(|name| entry.file_name() == OsStr::new(name))
            })
        })
    });
    if stand_in {
        return true;
    }
    let (Ok(canonical_dir), Ok(canonical_git)) = (dir.canonicalize(), git_dir.canonicalize())
    else {
        return false;
    };
    let Ok(roots) = clean_git(
        &canonical_dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-common-dir",
        ],
        budget,
    ) else {
        return false;
    };
    let Some(body) = roots.strip_suffix(b"\n") else {
        return false;
    };
    let mut lines = body.split(|&b| b == b'\n');
    let (Some(top), Some(admin), Some(common), None) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return false;
    };
    let canon = |raw: &[u8]| Path::new(OsStr::from_bytes(raw)).canonicalize().ok();
    if canon(top).as_deref() != Some(canonical_dir.as_path())
        || canon(admin).as_deref() != Some(canonical_git.as_path())
        || canon(common).as_deref() != Some(canonical_git.as_path())
    {
        return false;
    }
    let Ok(files) = clean_git(&canonical_dir, &["ls-files", "-z"], budget) else {
        return false;
    };
    let mut listed = files
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .peekable();
    listed.peek().is_none()
        || listed.any(|p| fs::symlink_metadata(canonical_dir.join(OsStr::from_bytes(p))).is_ok())
}

/// Walk `root` iteratively (holding at most one `ReadDir` open, never
/// following symlinks), check every entry's age and Git safety, and return the
/// bytes unlinking `root` releases. Multiply-linked inodes count once, and
/// only when all links lie within `root`.
fn idle_removal_bytes(
    root: &Path,
    kind: ScratchKind,
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
) -> Option<u64> {
    let mut pending = vec![(root.to_path_buf(), false)];
    let mut links: HashMap<(u64, u64), u64> = HashMap::new();
    let mut bytes = 0u64;
    while let Some((path, inside_verified_git)) = pending.pop() {
        if budget.exhausted() {
            return None;
        }
        let meta = fs::symlink_metadata(&path).ok()?;
        if !past_age_floor(&meta, max_age_secs, now) {
            return None;
        }
        if !meta.is_dir() {
            if meta.nlink() == 1 {
                bytes = bytes.saturating_add(meta.len());
            } else {
                let seen = links.entry((meta.dev(), meta.ino())).or_insert(0);
                *seen += 1;
                if *seen == meta.nlink() {
                    bytes = bytes.saturating_add(meta.len());
                }
            }
            continue;
        }

        let mut verified_dot_git = false;
        if inside_verified_git {
            if !matches!(resolve_name(&path, ".git"), Ok(None)) {
                return None;
            }
        } else {
            match kind {
                ScratchKind::Step => {
                    if !git_metadata_absent(&path) {
                        return None;
                    }
                }
                ScratchKind::Pytest => {
                    if !matches!(dir_has_bare_git_metadata(&path), Ok(false)) {
                        return None;
                    }
                    match resolve_name(&path, ".git") {
                        Ok(None) => {}
                        Ok(Some(git_meta)) if git_meta.file_type().is_dir() => {
                            if !is_standalone_git_dir(&path, &path.join(".git"), budget) {
                                return None;
                            }
                            verified_dot_git = true;
                        }
                        _ => return None,
                    }
                }
            }
        }

        let mut children = Vec::new();
        for entry in fs::read_dir(&path).ok()? {
            let entry = entry.ok()?;
            let child_in_git = inside_verified_git
                || (verified_dot_git && entry.file_name().eq_ignore_ascii_case(".git"));
            children.push((entry.path(), child_in_git));
        }
        pending.extend(children);
    }
    Some(bytes)
}

#[cfg(test)]
pub(super) fn remove_idle(
    path: &Path,
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
) -> Option<u64> {
    remove_idle_kind(
        path,
        ScratchKind::Step,
        max_age_secs,
        now,
        budget,
        &mut SeatReclaimOutcome::default(),
    )
}

fn remove_idle_kind(
    path: &Path,
    kind: ScratchKind,
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) -> Option<u64> {
    let bytes = idle_removal_bytes(path, kind, max_age_secs, now, budget)?;
    #[cfg(test)]
    super::tests::removal_measured(budget);
    if budget.exhausted() {
        return None;
    }
    let is_dir = fs::symlink_metadata(path).ok()?.is_dir();
    let result = if is_dir {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    if let Err(error) = result {
        outcome.cleanup_error = Some(format!("could not remove {}: {error}", path.display()));
        return None;
    }
    Some(bytes)
}

pub(super) fn reclaim_scratch(
    root: &Path,
    protected: &[PathBuf],
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    progress: &mut Progress,
    outcome: &mut SeatReclaimOutcome,
) {
    let cache = root.join("cache");
    let work = root.join("work");
    for dir in [root, &cache, &work] {
        if !scannable(root, dir) {
            continue;
        }
        let mut entries =
            match fs::read_dir(dir).and_then(|entries| entries.collect::<io::Result<Vec<_>>>()) {
                Ok(entries) => entries,
                Err(err) => {
                    outcome.cleanup_error =
                        Some(format!("could not list scratch directory {}: {err}", dir.display()));
                    return;
                }
            };
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            if budget.stops(outcome) {
                progress.unit(Phase::Scratch, dir, &entry.path());
                return;
            }
            let Ok(ty) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let matches = if dir == work {
                ty.is_dir() && is_work_step_name(&name)
            } else {
                (ty.is_dir() || ty.is_file())
                    && (is_step_scratch_name(&name) || (dir == root && is_tmp_step_name(&name)))
            };
            if !matches {
                continue;
            }
            let path = entry.path();
            if !progress.unit(Phase::Scratch, dir, &path) {
                continue;
            }
            if overlaps_checkout(&path, protected) || (ty.is_dir() && !git_metadata_absent(&path)) {
                continue;
            }
            outcome.scratch_scanned += 1;
            if let Some(bytes) =
                remove_idle_kind(&path, ScratchKind::Step, max_age_secs, now, budget, outcome)
            {
                outcome.scratch_removed += 1;
                outcome.scratch_bytes += bytes;
                outcome.bytes += bytes;
                outcome.removed.push(RemovedItem {
                    kind: "scratch".into(),
                    path: relative(root, &path),
                    branch: None,
                    tip: None,
                    bytes: Some(bytes),
                });
            } else if budget.stops(outcome) || outcome.cleanup_error.is_some() {
                return;
            }
        }
    }
}

fn is_pytest_run_name(name: &str) -> bool {
    name.strip_prefix("pytest-")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Confirm `root` holds pytest's own top-level layout: at least one numbered
/// `pytest-<N>` run directory, plus optional `pytest-current` symlink (pointing
/// to a sibling `pytest-<N>` inside `root`) and `garbage-<uuid-v4>` cleanup
/// directories. Any other top-level entry disqualifies the root.
fn has_pytest_layout(root: &Path, budget: &Budget) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    let mut has_run = false;
    for entry in entries {
        if budget.exhausted() {
            return false;
        }
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if file_type.is_dir() && is_pytest_run_name(&name) {
            has_run = true;
        } else if file_type.is_dir()
            && name.strip_prefix("garbage-").is_some_and(|id| {
                id.len() == 36
                    && uuid::Uuid::parse_str(id).is_ok_and(|id| id.get_version_num() == 4)
            })
        {
            continue;
        } else if name == "pytest-current" && file_type.is_symlink() {
            let Ok(target) = fs::read_link(entry.path()) else {
                return false;
            };
            if !target
                .parent()
                .is_some_and(|parent| parent == root || parent.as_os_str().is_empty())
                || !target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_pytest_run_name)
            {
                return false;
            }
        } else {
            return false;
        }
    }
    has_run
}

fn pytest_record_path(root: &Path, tmp: Option<&Path>, path: &Path) -> String {
    if path.starts_with(root) {
        relative(root, path)
    } else if let Some(tmp) = tmp.filter(|tmp| path.starts_with(tmp)) {
        format!("/tmp/{}", relative(tmp, path))
    } else {
        relative(root, path)
    }
}

pub(super) fn scannable_tmp(tmp: &Path, protected: &[PathBuf]) -> Option<PathBuf> {
    (real_dir(tmp) && git_metadata_absent(tmp))
        .then(|| tmp.canonicalize().ok())
        .flatten()
        .filter(|canonical| !overlaps_checkout(canonical, protected))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reap_pytest_trees(
    root: &Path,
    tmp: Option<&Path>,
    protected: &[PathBuf],
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    progress: &mut Progress,
    outcome: &mut SeatReclaimOutcome,
) {
    let mut roots: Vec<_> = [root.join("cache"), root.join("work")]
        .into_iter()
        .filter(|dir| scannable(root, dir))
        .collect();
    roots.extend(tmp.map(Path::to_owned));
    roots.sort();
    let mut visited = 0;
    for base in roots {
        let mut pending = vec![(base.clone(), 0)];
        while let Some((path, depth)) = pending.pop() {
            if !progress.include_subtree(Phase::Pytest, &base, &path) {
                continue;
            }
            if budget.exhausted() || visited >= PYTEST_DISCOVERY_MAX_ENTRIES {
                // The current entry has not been inspected. Never move a
                // cursor backwards while retracing its ancestors.
                progress.unit(Phase::Pytest, &base, &path);
                if !budget.stops(outcome) {
                    outcome.cleanup_error = Some("pytest discovery reached its entry limit".into());
                }
                return;
            }
            visited += 1;
            if !real_dir(&path) || protected.iter().any(|checkout| path.starts_with(checkout)) {
                continue;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if depth > 0 && PYTEST_DISCOVERY_SKIP.contains(&name.as_ref()) {
                continue;
            }
            if !git_metadata_absent(&path) {
                continue;
            }
            if depth > 0
                && name
                    .strip_prefix(PYTEST_ROOT_PREFIX)
                    .is_some_and(|user| !user.is_empty())
            {
                if !progress.unit(Phase::Pytest, &base, &path)
                    || overlaps_checkout(&path, protected)
                {
                    continue;
                }
                reap_pytest_tree(root, tmp, &path, max_age_secs, now, budget, outcome);
                if budget.stops(outcome) || outcome.cleanup_error.is_some() {
                    return;
                }
            } else if depth < PYTEST_DISCOVERY_MAX_DEPTH {
                progress.unit(Phase::Pytest, &base, &path);
                let mut paths = match fs::read_dir(&path).and_then(|entries| {
                    entries
                        .map(|entry| entry.map(|e| e.path()))
                        .collect::<io::Result<Vec<_>>>()
                }) {
                    Ok(paths) => paths,
                    Err(err) => {
                        outcome.cleanup_error = Some(format!(
                            "could not list pytest search directory {}: {err}",
                            path.display()
                        ));
                        return;
                    }
                };
                paths.sort_unstable();
                pending.extend(paths.into_iter().rev().map(|p| (p, depth + 1)));
            }
        }
    }
}

fn reap_pytest_tree(
    root: &Path,
    tmp: Option<&Path>,
    path: &Path,
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) {
    if !has_pytest_layout(path, budget) {
        return;
    }
    outcome.pytest_scanned += 1;
    let Some(bytes) =
        remove_idle_kind(path, ScratchKind::Pytest, max_age_secs, now, budget, outcome)
    else {
        return;
    };
    outcome.pytest_removed += 1;
    if path.starts_with(root) {
        outcome.pytest_bytes += bytes;
        outcome.bytes += bytes;
    } else {
        outcome.tmp_pytest_bytes += bytes;
    }
    outcome.removed.push(RemovedItem {
        kind: "pytest".into(),
        path: pytest_record_path(root, tmp, path),
        branch: None,
        tip: None,
        bytes: Some(bytes),
    });
}

fn is_uv_bucket_dir(name: &str) -> bool {
    name.rsplit_once("-v").is_some_and(|(bucket, version)| {
        UV_CACHE_BUCKETS.contains(&bucket)
            && !version.is_empty()
            && version.bytes().all(|b| b.is_ascii_digit())
    })
}

fn is_uv_git_bucket(name: &str) -> bool {
    name.strip_prefix("git-v")
        .is_some_and(|version| !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()))
}

fn has_valid_cache_tag(cache: &Path) -> bool {
    read_small_regular(&cache.join("CACHEDIR.TAG"), MARKER_READ_LIMIT)
        .is_some_and(|text| text.starts_with(CACHE_TAG_SIGNATURE))
}

/// Probe `cache/.lock` without blocking, creating, or following a symlink.
/// Returns `true` if another process holds `uv`'s advisory flock or if `.lock`
/// exists as a non-regular or unreadable entry.
fn uv_lock_is_busy(cache: &Path) -> bool {
    let lock_path = cache.join(".lock");
    match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)
    {
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Ok(file) => {
            if !file.metadata().is_ok_and(|meta| meta.is_file()) {
                return true;
            }
            !matches!(crate::fs_util::FileLock::try_lock_exclusive_file(file), Ok(Some(_)))
        }
        Err(_) => true,
    }
}

fn resolve_uv_executable(uv: &Path) -> Option<PathBuf> {
    if uv.components().count() == 1 && !uv.is_absolute() {
        crate::fs_util::find_executable_on_path(uv.to_str()?)
    } else {
        crate::fs_util::is_executable(uv).then(|| uv.to_path_buf())
    }
}

/// Whether `dir` carries only `uv`'s 0-byte `.git` placeholder file (used by
/// `uv` to stop package builds inside its cache from discovering an outer
/// repository) or no Git metadata at all.
fn dir_git_absent_or_uv_placeholder(dir: &Path) -> bool {
    if !matches!(dir_has_bare_git_metadata(dir), Ok(false)) {
        return false;
    }
    match resolve_name(dir, ".git") {
        Ok(None) => true,
        Ok(Some(meta)) => meta.file_type().is_file() && meta.len() == 0,
        Err(_) => false,
    }
}

/// Whether a bare repository inside `git-v<N>/db/...` is self-contained
/// (no linked worktrees, no `commondir`, no `index`, and no `core.worktree`).
fn is_standalone_uv_bare_db(dir: &Path, budget: &Budget) -> bool {
    for forbidden in ["commondir", "worktrees", "index"] {
        if !matches!(resolve_name(dir, forbidden), Ok(None)) {
            return false;
        }
    }
    let Ok(canonical) = dir.canonicalize() else {
        return false;
    };
    let Ok(is_bare) = clean_git(&canonical, &["rev-parse", "--is-bare-repository"], budget) else {
        return false;
    };
    if is_bare != b"true\n" {
        return false;
    }
    // `git config --get core.worktree` exits 1 with empty stderr when unset.
    clean_git(&canonical, &["config", "--get", "core.worktree"], budget).is_err()
}

/// Walk `cache/uv`, verifying every entry belongs to `uv` (when `verify` is
/// `true`) and summing inode-deduplicated file bytes.
fn measure_uv_cache(cache: &Path, verify: bool, budget: &Budget) -> Option<u64> {
    let mut pending = vec![(cache.to_path_buf(), false)];
    let mut links: HashMap<(u64, u64), u64> = HashMap::new();
    let mut bytes = 0u64;
    while let Some((path, inside_verified_git)) = pending.pop() {
        if budget.exhausted() {
            return None;
        }
        let meta = fs::symlink_metadata(&path).ok()?;
        let rel = path.strip_prefix(cache).ok()?;

        if verify && rel.components().count() == 1 {
            let name = rel.to_str()?;
            let allowed = if meta.file_type().is_file() {
                UV_ROOT_FILES.contains(&name) || (name == ".git" && meta.len() == 0)
            } else if meta.file_type().is_dir() {
                is_uv_bucket_dir(name)
            } else {
                false
            };
            if !allowed {
                return None;
            }
        }

        if !meta.is_dir() {
            if meta.nlink() == 1 {
                bytes = bytes.saturating_add(meta.len());
            } else {
                let seen = links.entry((meta.dev(), meta.ino())).or_insert(0);
                *seen += 1;
                if *seen == meta.nlink() {
                    bytes = bytes.saturating_add(meta.len());
                }
            }
            continue;
        }

        let mut verified_dot_git = false;
        let mut verified_bare_db = false;
        if verify {
            if inside_verified_git {
                if !matches!(resolve_name(&path, ".git"), Ok(None)) {
                    return None;
                }
            } else {
                let mut comps = rel.components();
                let in_git_bucket = matches!(
                    comps.next(),
                    Some(Component::Normal(first)) if first.to_str().is_some_and(is_uv_git_bucket)
                );
                let in_git_db = in_git_bucket
                    && matches!(comps.next(), Some(Component::Normal(second)) if second == "db")
                    && comps.next().is_some();
                if !in_git_bucket {
                    if !dir_git_absent_or_uv_placeholder(&path) {
                        return None;
                    }
                } else {
                    match (dir_has_bare_git_metadata(&path), resolve_name(&path, ".git")) {
                        (Ok(false), Ok(None)) => {}
                        (Ok(false), Ok(Some(git_meta)))
                            if git_meta.file_type().is_file() && git_meta.len() == 0 => {}
                        (Ok(false), Ok(Some(git_meta))) if git_meta.file_type().is_dir() => {
                            if !is_standalone_git_dir(&path, &path.join(".git"), budget) {
                                return None;
                            }
                            verified_dot_git = true;
                        }
                        (Ok(true), Ok(None))
                            if in_git_db && is_standalone_uv_bare_db(&path, budget) =>
                        {
                            verified_bare_db = true;
                        }
                        _ => return None,
                    }
                }
            }
        }

        let mut children = Vec::new();
        for entry in fs::read_dir(&path).ok()? {
            let entry = entry.ok()?;
            let child_in_git = inside_verified_git
                || verified_bare_db
                || (verified_dot_git && entry.file_name().eq_ignore_ascii_case(".git"));
            children.push((entry.path(), child_in_git));
        }
        pending.extend(children);
    }
    Some(bytes)
}

pub(super) fn prune_uv_cache(
    root: &Path,
    uv: &Path,
    protected: &[PathBuf],
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) {
    let parent = root.join("cache");
    let cache = parent.join("uv");
    if !scannable(root, &parent)
        || !real_dir(&cache)
        || overlaps_checkout(&cache, protected)
        || !has_valid_cache_tag(&cache)
    {
        return;
    }
    if budget.stops(outcome) {
        return;
    }
    let Some(uv_bin) = resolve_uv_executable(uv) else {
        return;
    };
    if uv_lock_is_busy(&cache) {
        log::debug!("seat_reclaim: uv cache lock busy at {}", cache.display());
        return;
    }
    let Ok(canonical_cache) = cache.canonicalize() else {
        return;
    };
    let before = measure_uv_cache(&canonical_cache, true, budget);
    if budget.stops(outcome) {
        return;
    }
    let Some(before) = before else {
        return;
    };
    let mut command = Command::new(uv_bin);
    command
        .args(["cache", "prune", "--offline", "--cache-dir"])
        .arg(&canonical_cache)
        .env("UV_NO_CONFIG", "1")
        .env("UV_NO_PROGRESS", "1")
        .env("UV_OFFLINE", "1")
        .env("UV_PYTHON_DOWNLOADS", "never")
        .stdin(Stdio::null());
    let ran = match run_bounded(command, budget.cap(UV_PRUNE_TIMEOUT)) {
        Ok(Completion::Exited(output)) => output.status.success(),
        Ok(Completion::TimedOut { .. }) => {
            log::debug!("seat_reclaim: uv cache prune timed out for {}", canonical_cache.display());
            false
        }
        Err(error) => {
            log::debug!("seat_reclaim: uv cache not pruned: {error}");
            false
        }
    };
    if !ran {
        outcome.cleanup_error = Some("uv cache prune did not finish successfully".into());
    }
    if budget.stops(outcome) || !ran {
        return;
    }
    let after = measure_uv_cache(&canonical_cache, false, budget).unwrap_or(before);
    budget.stops(outcome);
    outcome.uv_cache_bytes = before.saturating_sub(after);
    outcome.bytes += outcome.uv_cache_bytes;
}
