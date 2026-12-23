//! Name-independent Cargo build trees inside a worktree (#11193).
//!
//! Agents pick their own `CARGO_TARGET_DIR` names (`.loom-target/`,
//! `.loom/target-doctor-<N>/`, `target-wt/`, `.cargo-target-doctor-<N>/`), so
//! neither the fixed-name artifact list (`target/`, `node_modules/`, ...) nor
//! the five Loom bookkeeping markers recognise them. Left alone, one such
//! directory pins a merged `pr-<N>` worktree as "untracked user work" forever.
//!
//! This module answers two questions, both by content and never by name:
//!
//! 1. **Discovery** ([`discover_build_roots`]): which directories below a
//!    worktree carry a content-verified cargo marker ([`super::is_build_tree_marker`]).
//!    The walk is bounded, never descends through a symlink, and only accepts
//!    a marker that is a regular file.
//! 2. **Proof** ([`prove_build_tree`]): whether such a directory holds nothing
//!    but cargo's own layout. A marker proves cargo *wrote* in the directory;
//!    it does not prove every sibling is disposable. The proof is an
//!    allow-list: every top-level entry must be a cargo root file, a
//!    cargo/tool-owned output directory, a profile directory (carries a
//!    `.fingerprint/` and only profile-shaped entries), or a target-triple
//!    directory holding only profile directories. Anything else — a `.rs`
//!    file, a `src/`, a symlink, a stray note — fails the proof and the
//!    directory is kept as user work. The proof stops at cargo-owned
//!    namespaces such as `deps/`, `build/`, `.fingerprint/` and
//!    `incremental/`. Its callers delete the whole root, so a layout it does
//!    not list is kept: widen it only with a check of the files it admits.
//!
//! [`generated_dirs`] is separate from both. It names the few folders a
//! caller may remove while everything else in the root stays, so it accepts
//! roots the proof refuses.
//!
//! Neither answer authorizes removing a worktree by itself. The `pr-<N>`
//! classifier uses [`has_untracked_user_work`] only to stop proven build
//! output from *counting as* untracked user work; every other gate (sentinel,
//! processes, editable installs, PR state, grace, tracked changes) still runs.
//!
//! Beside them sit the two questions the reaper asks of any directory it is
//! about to remove by name, cargo's or not: does the worktree's index track a
//! file under it (`index_tracks_files_under`), and does it hold a Git repository
//! of its own, which the index cannot see ([`nested_repository`], #17654).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, DirEntry};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{is_build_tree_marker, BUILD_TREE_MARKERS};

/// Deepest build root discovery reports: `.loom/target-doctor-1` is depth 2.
const DISCOVERY_MAX_DEPTH: usize = 3;

/// Directory entries discovery visits before giving up (an unfound root is
/// simply kept, the safe direction).
const DISCOVERY_MAX_ENTRIES: usize = 50_000;

/// Largest marker that is read. Cargo's own are a few KiB at most.
const MARKER_READ_LIMIT: u64 = 1024 * 1024;

/// Never descended into: git metadata and the fixed-name dependency trees.
const DISCOVERY_SKIP: &[&str] = &[".git", "node_modules", ".venv"];

/// Regular files cargo writes at a target root.
const ROOT_FILES: &[&str] = &[
    "CACHEDIR.TAG",
    ".rustc_info.json",
    ".future-incompat-report.json",
    ".cargo-lock",
    ".package-cache",
];

/// Output directories cargo (or a cargo subcommand) owns at a target root.
const OPAQUE_ROOT_DIRS: &[&str] = &[
    "doc",
    "package",
    "tmp",
    "nextest",
    "criterion",
    "llvm-cov-target",
];

/// Directories inside a profile directory (`debug/`, `release/`, `<custom>/`).
const PROFILE_SUBDIRS: &[&str] = &[".fingerprint", "build", "deps", "examples", "incremental"];

/// Regular files inside a profile directory with no extension to judge by.
const PROFILE_FILES: &[&str] = &[".cargo-lock", ".cargo-artifact-lock"];

/// Extensions of uplifted cargo outputs in a profile directory.
const PROFILE_FILE_EXTS: &[&str] = &[
    "d", "rlib", "rmeta", "so", "dylib", "a", "dll", "lib", "pdb", "exp", "wasm", "exe",
];

/// A directory below a worktree that carries a content-verified cargo marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildRoot {
    /// Worktree-relative path, `/`-separated, no trailing slash.
    pub rel: String,
    /// The entry itself is a symlink: reported so it can be kept with a
    /// reason, never descended into or removed.
    pub symlink: bool,
}

/// Whether `dir` holds a cargo marker that is a regular file (not a symlink
/// that could point outside the worktree) of a sane size with genuine cargo
/// content.
fn has_regular_marker(dir: &Path) -> bool {
    BUILD_TREE_MARKERS.iter().any(|name| {
        crate::fs_util::read_regular_bounded(&dir.join(name), MARKER_READ_LIMIT)
            .is_some_and(|bytes| is_build_tree_marker(name, &bytes))
    })
}

/// Whether the symlink at `path` points at a marked directory. Used only to
/// report a symlinked root (so it is kept with a reason): the link is never
/// walked, measured or removed.
fn symlink_targets_build_tree(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
        && BUILD_TREE_MARKERS
            .iter()
            .any(|name| fs::read(path.join(name)).is_ok_and(|b| is_build_tree_marker(name, &b)))
}

/// Every marked directory below `worktree` (never the worktree itself), up
/// to [`DISCOVERY_MAX_DEPTH`] deep, sorted by path. A found root is not
/// descended into, so nested markers under it are not reported separately.
#[must_use]
pub fn discover_build_roots(worktree: &Path) -> Vec<BuildRoot> {
    walk_build_roots(worktree, &|| false, &symlink_targets_build_tree)
}

/// [`discover_build_roots`] for a caller confined to `worktree`: a symlink is
/// passed over without opening anything behind it, and the walk ends as soon
/// as `stop` says so. Worktree-relative paths of the real roots found.
#[must_use]
pub fn discover_own_build_roots(worktree: &Path, stop: &dyn Fn() -> bool) -> Vec<String> {
    walk_build_roots(worktree, stop, &|_| false)
        .into_iter()
        .map(|root| root.rel)
        .collect()
}

fn walk_build_roots(
    worktree: &Path,
    stop: &dyn Fn() -> bool,
    report_symlink: &dyn Fn(&Path) -> bool,
) -> Vec<BuildRoot> {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(worktree.to_path_buf(), String::new(), 0)];
    let mut visited = 0usize;
    'walk: while let Some((dir, rel, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > DISCOVERY_MAX_ENTRIES || stop() {
                break 'walk;
            }
            // BuildRoot carries a UTF-8 path. A lossy spelling could identify
            // a different directory when the caller joins it to the worktree.
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if DISCOVERY_SKIP.contains(&name.as_str()) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let child_rel = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let path = entry.path();
            if file_type.is_symlink() {
                if report_symlink(&path) {
                    found.push(BuildRoot {
                        rel: child_rel,
                        symlink: true,
                    });
                }
                continue;
            }
            // The caller checks tracking against the outer worktree's index.
            // A submodule, linked checkout or embedded repository has its own.
            if !file_type.is_dir() || !crate::fs_util::git_metadata_absent(&path) {
                continue;
            }
            if has_regular_marker(&path) {
                found.push(BuildRoot {
                    rel: child_rel,
                    symlink: false,
                });
            } else if depth + 1 < DISCOVERY_MAX_DEPTH {
                stack.push((path, child_rel, depth + 1));
            }
        }
    }
    found.sort_by(|a, b| a.rel.cmp(&b.rel));
    found
}

fn is_executable_file(entry: &DirEntry) -> bool {
    entry
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// One entry of a profile directory: cargo's own subdirectories, its lock
/// files, uplifted artifacts by extension, an executable binary, or a
/// `.dSYM` bundle (a symlink into `deps/` on macOS).
fn profile_entry_ok(entry: &DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy().into_owned();
    let Ok(file_type) = entry.file_type() else {
        return false;
    };
    if file_type.is_symlink() {
        return name.ends_with(".dSYM");
    }
    if file_type.is_dir() {
        return PROFILE_SUBDIRS.contains(&name.as_str()) || name.ends_with(".dSYM");
    }
    if !file_type.is_file() {
        return false;
    }
    if PROFILE_FILES.contains(&name.as_str()) {
        return true;
    }
    match Path::new(&name).extension().and_then(|e| e.to_str()) {
        Some(ext) => PROFILE_FILE_EXTS.contains(&ext),
        None => is_executable_file(entry),
    }
}

/// A cargo profile directory: a real `.fingerprint/` and nothing but
/// profile-shaped entries.
fn is_profile_dir(dir: &Path) -> bool {
    if !fs::symlink_metadata(dir.join(".fingerprint")).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    fs::read_dir(dir)
        .is_ok_and(|mut entries| entries.all(|e| e.is_ok_and(|e| profile_entry_ok(&e))))
}

/// A target-triple directory (`x86_64-unknown-linux-gnu/`): non-empty, and
/// only profile directories or `doc/` inside it.
fn is_triple_dir(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut any = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        any = true;
        let real_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if !real_dir || !(entry.file_name() == "doc" || is_profile_dir(&entry.path())) {
            return false;
        }
    }
    any
}

/// The profile directories whose generated folders [`generated_dirs`] names.
const GENERATED_PROFILES: [&str; 2] = ["debug", "release"];

/// The folders of a profile directory that hold only what cargo and its
/// build scripts generate. `.fingerprint` comes first: without it cargo
/// rebuilds, whatever else an interrupted removal left behind.
const GENERATED_SUBDIRS: [&str; 4] = [".fingerprint", "build", "deps", "incremental"];

/// The generated folders of the cargo build root `root`: `.fingerprint`,
/// `build`, `deps` and `incremental` under `debug` and `release`, at the root
/// and in each child cargo marked as a target directory of its own (a
/// target-triple directory). The caller has verified the root's own marker.
///
/// Every component, the root and the folder itself included, is a real
/// directory without Git metadata. A repository anywhere on that path has an
/// index of its own, so the caller's check of the outer index says nothing
/// about the files below it. A component that cannot be inspected counts as
/// one that holds a repository.
///
/// Unlike [`prove_build_tree`] this says nothing about the rest of the root:
/// agents keep notes, logs and whole checkouts beside these folders, and a
/// caller that removes only what is named here leaves all of that in place.
///
/// Names nothing once `stop` says so: a root can have any number of children.
#[must_use]
pub fn generated_dirs(root: &Path, stop: &dyn Fn() -> bool) -> Vec<PathBuf> {
    let own_dir = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
            && crate::fs_util::git_metadata_absent(path)
    };
    if !own_dir(root) {
        return Vec::new();
    }
    let mut targets = vec![root.to_path_buf()];
    if let Ok(entries) = fs::read_dir(root) {
        let mut marked: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .take_while(|_| !stop())
            .filter(|path| own_dir(path) && has_regular_marker(path))
            .collect();
        marked.sort();
        targets.extend(marked);
    }
    if stop() {
        return Vec::new();
    }
    targets
        .iter()
        .flat_map(|target| GENERATED_PROFILES.map(|name| target.join(name)))
        .filter(|profile| own_dir(profile))
        .flat_map(|profile| GENERATED_SUBDIRS.map(|name| profile.join(name)))
        .filter(|dir| own_dir(dir))
        .collect()
}

/// Prove that `dir` is nothing but a cargo build tree, or say why not.
///
/// # Errors
///
/// A human-readable reason the directory must be kept: it is a symlink or not
/// a directory, carries no regular content-verified marker, or holds an entry
/// outside cargo's target layout (mixed content).
pub fn prove_build_tree(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("cannot stat: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err("is a symlink: not followed".to_string());
    }
    if !meta.is_dir() {
        return Err("is not a directory".to_string());
    }
    if !has_regular_marker(dir) {
        return Err(
            "holds no content-verified cargo marker (CACHEDIR.TAG / .rustc_info.json)".to_string()
        );
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot list: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot list: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry
            .file_type()
            .map_err(|e| format!("cannot stat {name}: {e}"))?;
        let ok = if file_type.is_symlink() {
            false
        } else if file_type.is_file() {
            ROOT_FILES.contains(&name.as_str())
        } else if file_type.is_dir() {
            let path = entry.path();
            OPAQUE_ROOT_DIRS.contains(&name.as_str())
                || is_profile_dir(&path)
                || is_triple_dir(&path)
        } else {
            false
        };
        if !ok {
            return Err(format!(
                "holds `{name}`, which is not part of a cargo target layout — mixed content is kept"
            ));
        }
    }
    Ok(())
}

/// Git's output with every pathspec read as the plain path it is, whatever
/// pathspec settings the environment holds. Git refuses to combine the others
/// with `--literal-pathspecs`, so they are dropped.
fn git(worktree: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .arg("--literal-pathspecs")
        .args(args)
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Resolve the checkout itself, including the reciprocal registration of a
/// linked worktree. Git's normal upward search can otherwise select a parent
/// clone when a nested worktree loses its .git file.
pub(crate) fn checkout_git_dir(worktree: &Path) -> Option<PathBuf> {
    let worktree = worktree.canonicalize().ok()?;
    let dot_git = worktree.join(".git");
    let marker = dot_git.symlink_metadata().ok()?;
    let roots = git(
        &worktree,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-common-dir",
        ],
    )?;
    let mut paths = roots.strip_suffix(b"\n")?.split(|&byte| byte == b'\n');
    let top = Path::new(OsStr::from_bytes(paths.next()?))
        .canonicalize()
        .ok()?;
    let admin = Path::new(OsStr::from_bytes(paths.next()?))
        .canonicalize()
        .ok()?;
    let common = Path::new(OsStr::from_bytes(paths.next()?))
        .canonicalize()
        .ok()?;
    if paths.next().is_some() || top != worktree {
        return None;
    }
    if marker.is_file() {
        // Git can store this backlink relative to the administration directory.
        let backlink = crate::fs_util::read_regular_bounded(&admin.join("gitdir"), 65536)?;
        let path = Path::new(OsStr::from_bytes(backlink.strip_suffix(b"\n")?));
        (admin.parent()? == common.join("worktrees")
            && admin.join(path).canonicalize().ok()? == dot_git)
            .then_some(admin)
    } else {
        (marker.is_dir() && admin == dot_git && common == admin).then_some(admin)
    }
}

/// Entries of a `.git` directory that hold no commit and no name for one.
const GIT_STAND_IN: &[&str] = &["HEAD", "config", "description", "hooks", "info"];

/// Whether the `.git` directory in `dir` serves no checkout but `dir`, so its
/// history can go when `dir` does. `false` when Git cannot say.
///
/// `core.worktree` can name a checkout elsewhere, which Git resolves. After
/// `git init --separate-git-dir` only that checkout's own gitfile records the
/// link, and Git takes `dir` for the working tree. What gives it away is an
/// index that lists files of which none is here.
///
/// Tests also fake a repository with a bare `.git` directory. One holding
/// nothing but [`GIT_STAND_IN`] entries has no history to lose.
pub(crate) fn owns_its_git_dir(dir: &Path) -> bool {
    let stand_in = fs::read_dir(dir.join(".git")).is_ok_and(|mut entries| {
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
    if checkout_git_dir(dir).is_none() {
        return false;
    }
    git(dir, &["ls-files", "-z"]).is_some_and(|files| {
        files.is_empty() || paths(&files).any(|file| fs::symlink_metadata(dir.join(file)).is_ok())
    })
}

/// The paths of a NUL-terminated Git listing.
fn paths(listing: &[u8]) -> impl Iterator<Item = &Path> {
    listing
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| Path::new(OsStr::from_bytes(path)))
}

/// The worktree-relative files at `rel` that make the checkout dirty as
/// untracked, or `None` when Git cannot list them.
pub(crate) fn untracked_files_under(worktree: &Path, rel: &str) -> Option<Vec<PathBuf>> {
    git(
        worktree,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--",
            rel,
        ],
    )
    .map(|listing| paths(&listing).map(Path::to_path_buf).collect())
}

/// Whether the index or HEAD records a submodule at a directory above `rel`.
/// Its files are tracked in its own index, so the outer one lists nothing
/// below it. With its `.git` missing, that record is the only sign of it.
fn below_a_submodule(worktree: &Path, rel: &str) -> Option<bool> {
    let above: Vec<&str> = rel.match_indices('/').map(|(i, _)| &rel[..i]).collect();
    // Git would list everything without a pathspec.
    if above.is_empty() {
        return Some(false);
    }
    for query in [
        &["ls-files", "--stage", "-z", "--"][..],
        &["ls-tree", "-z", "--full-tree", "HEAD", "--"][..],
    ] {
        // Both print `<mode> <object...>\t<path>`.
        let records = git(worktree, &[query, &above[..]].concat())?;
        let submodule = records.split(|&byte| byte == 0).any(|record| {
            record.starts_with(b"160000 ")
                && above.iter().any(|dir| {
                    record
                        .strip_suffix(dir.as_bytes())
                        .is_some_and(|rest| rest.ends_with(b"\t"))
                })
        });
        if submodule {
            return Some(true);
        }
    }
    Some(false)
}

/// Git's cached-path listing for the fixed-name artifact sweep.
pub(crate) fn index_tracks_files_under(worktree: &Path, rel: &str) -> Option<bool> {
    git(worktree, &["ls-files", "-z", "--", rel]).map(|paths| !paths.is_empty())
}

/// Whether the worktree's index or HEAD tracks anything at `rel`.
/// An unavailable index or an inconclusive Git query returns `None`, and so
/// does a path below a recorded submodule, which has an index of its own.
#[must_use]
pub fn tracks_files_under(worktree: &Path, rel: &str) -> Option<bool> {
    // ls-files can succeed with an empty listing when the index is missing.
    // Linked worktrees have their own index, so resolve its path through Git.
    let index = git(worktree, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let index = Path::new(OsStr::from_bytes(index.strip_suffix(b"\n")?));
    if index != checkout_git_dir(worktree)?.join("index")
        || !fs::symlink_metadata(index).ok()?.is_file()
    {
        return None;
    }
    if index_tracks_files_under(worktree, rel)? {
        return Some(true);
    }
    if below_a_submodule(worktree, rel)? {
        return None;
    }
    // A staged removal leaves paths tracked in HEAD even when the index
    // no longer lists them. A tree entry suffices without listing its files.
    let head_entries = git(worktree, &["ls-tree", "-z", "--full-tree", "HEAD", "--", rel])?;
    Some(!head_entries.is_empty())
}

/// What `name` resolves to inside `dir`, without following it when it is a
/// symlink, or `None` when the volume resolves no such name.
///
/// This is the volume's own lookup, the one Git performs when it opens
/// `.git`, so the stored spelling does not have to match byte for byte: on a
/// case-insensitive, case-preserving volume a gitfile stored as `.GiT` is
/// found here exactly as Git finds it (#17654 review).
fn resolve_name(dir: &Path, name: &str) -> io::Result<Option<fs::FileType>> {
    match fs::symlink_metadata(dir.join(name)) {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Git metadata at or below the directory `rel` of `worktree`, in the forms
/// the worktree's own index says nothing about ([`tracks_files_under`]
/// answers "nothing tracked" for every one of them, #17654):
///
/// - a `.git` in a directory: a directory (an ordinary checkout), a file (a
///   linked worktree or submodule checkout, whose uncommitted edits sit
///   beside it), or anything else by that name;
/// - a directory holding `HEAD` with either `objects` or `commondir`: a
///   Git directory can keep its objects elsewhere and still hold private refs.
///
/// `Ok(Some(_))` names the first one met, as its worktree-relative directory
/// and its form; `Ok(None)` means every directory was listed and none holds
/// any. Whether a directory holds one of those names is the volume's answer
/// ([`resolve_name`]), never a comparison against the spellings the listing
/// returned: Git resolves the same names through the same lookup. Names alone
/// decide. Nothing is opened or validated, so a damaged repository counts,
/// and so does one that is nobody's work (a dependency's fixture, a tool's
/// cache clone, a leftover test fixture): nothing on disk tells those from a
/// person's unpublished commits.
///
/// A symlink is never followed, since what is behind one is not removed with
/// the directory. The walk sets no depth or entry bound of its own: the
/// caller's size measurement already visits every entry of the same tree, and
/// a bound would keep exactly the largest directories for good.
///
/// # Errors
///
/// The walk could not finish (a directory could not be listed, an entry's
/// type could not be read, or the volume could not say whether a Git name
/// resolves), so the directory is not proven free of a repository. Callers
/// keep it.
pub fn nested_repository(worktree: &Path, rel: &str) -> Result<Option<String>, String> {
    nested_repository_with(worktree, rel, &resolve_name)
}

/// [`nested_repository`] with the name lookup injected, so a test on a
/// case-sensitive volume can stand in a case-insensitive one.
fn nested_repository_with(
    worktree: &Path,
    rel: &str,
    resolve: &dyn Fn(&Path, &str) -> io::Result<Option<fs::FileType>>,
) -> Result<Option<String>, String> {
    let root = worktree.join(rel);
    let meta = fs::symlink_metadata(&root).map_err(|e| format!("cannot list {rel}: {e}"))?;
    if meta.is_symlink() {
        return Err(format!("cannot list {rel}: symlink"));
    }
    let mut stack = vec![(root, rel.to_string())];
    while let Some((dir, rel)) = stack.pop() {
        let unlisted = |e: io::Error| format!("cannot list {rel}: {e}");
        let mut subdirs = Vec::new();
        for entry in fs::read_dir(&dir).map_err(unlisted)? {
            let entry = entry.map_err(unlisted)?;
            let child_rel = format!("{rel}/{}", entry.file_name().to_string_lossy());
            let file_type = entry
                .file_type()
                .map_err(|e| format!("cannot stat {child_rel}: {e}"))?;
            if file_type.is_dir() {
                subdirs.push((entry.path(), child_rel));
            }
        }
        let resolved = |name: &str| {
            resolve(&dir, name).map_err(|e| format!("cannot look up {rel}/{name}: {e}"))
        };
        if let Some(file_type) = resolved(".git")? {
            let form = if file_type.is_dir() {
                "directory"
            } else if file_type.is_file() {
                "file"
            } else {
                "entry"
            };
            return Ok(Some(format!("{rel} (`.git` {form})")));
        }
        if resolved("HEAD")?.is_some() {
            for marker in ["objects", "commondir"] {
                if resolved(marker)?.is_some() {
                    return Ok(Some(format!("{rel} (bare: `HEAD` and `{marker}`)")));
                }
            }
        }
        stack.extend(subdirs);
    }
    Ok(None)
}

/// The outermost proper ancestor directory of `path` (worktree-relative)
/// carrying a regular, content-verified marker.
fn outermost_marked_ancestor<'p>(
    worktree: &Path,
    path: &'p str,
    marked: &mut HashMap<String, bool>,
) -> Option<&'p str> {
    path.match_indices('/')
        .map(|(i, _)| &path[..i])
        .find(|dir| {
            *marked
                .entry((*dir).to_string())
                .or_insert_with(|| has_regular_marker(&worktree.join(dir)))
        })
}

/// True if `worktree` holds untracked, non-ignored files that are neither
/// Loom's own sentinels ([`crate::worktree_ops::safety::is_loom_own_untracked_path`])
/// nor inside a proven, untracked-only cargo build tree ([`prove_build_tree`]).
///
/// The `pr-<N>` twin of [`crate::worktree_ops::safety::has_untracked_files`]
/// (#11193). A file under a marked directory whose proof fails — a `.rs`
/// beside a valid `CACHEDIR.TAG`, a truncated signature, a symlink — still
/// counts as user work. A `git` failure reports `false`, the same
/// fail-toward-proceed convention (and the same bounding gates) as
/// `has_untracked_files`.
#[must_use]
pub fn has_untracked_user_work(worktree: &Path) -> bool {
    if !worktree.is_dir() {
        return false;
    }
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["ls-files", "-z", "--others", "--exclude-standard"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut marked: HashMap<String, bool> = HashMap::new();
    let mut proven: HashMap<String, bool> = HashMap::new();
    for path in stdout.split('\0').filter(|p| !p.is_empty()) {
        if crate::worktree_ops::safety::is_loom_own_untracked_path(path) {
            continue;
        }
        let Some(root) = outermost_marked_ancestor(worktree, path, &mut marked) else {
            return true;
        };
        let ok = *proven.entry(root.to_string()).or_insert_with(|| {
            prove_build_tree(&worktree.join(root)).is_ok()
                && tracks_files_under(worktree, root) == Some(false)
        });
        if !ok {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "build_tree_tests.rs"]
pub(crate) mod tests;
