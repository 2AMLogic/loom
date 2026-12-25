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
//! 2. **Proof** ([`prove_build_tree`]): whether such a directory is laid out
//!    as a cargo target root at all. A marker proves cargo *wrote* in the
//!    directory; it does not prove every sibling is disposable. The proof is
//!    an allow-list of shapes: every top-level entry must be a cargo root
//!    file, a cargo/tool-owned output directory, a profile directory (carries
//!    the directory cargo keeps a unit's fingerprint in, in either layout
//!    below, and only profile-shaped entries), or a target-triple directory
//!    holding only profile directories and the files cargo writes beside
//!    them. Anything else — a `.rs` file, a `src/`, a symlink, a stray note
//!    — fails the proof and the directory is kept as user work. The proof
//!    stops at cargo-owned namespaces (`deps/`, `build/`, `.fingerprint/`,
//!    `incremental/`, ...) and says nothing about what is inside them.
//! 3. **Ownership** ([`cargo_owned`]): which files inside a proven root are
//!    cargo's. A shape is not a provenance: a person can save a file into
//!    `deps/`, `doc/` or `build/<pkg>/out/` as easily as anywhere else, and
//!    the operator ruled that the host may not discard it (#17652). So a
//!    file is cargo's only when one of cargo's own records in the same tree
//!    accounts for it — a fingerprint, a dep-info rule, a build-script run
//!    record, or a hard link to a file one of those names — and every other
//!    file is kept, wherever it lies. Output no record lists (a build
//!    script's `OUT_DIR` files, `incremental/`, `doc/`, `tmp/`) stays on disk
//!    for that reason.
//!
//! Two layouts of a profile are read, told one from the other by where a
//! unit's fingerprint record lies ([`Layout`]). The pinned toolchain puts
//! every unit's records in `.fingerprint/<unit>/` and what it built in
//! `deps/`. Cargo 1.100, the default `stable` on a worker, gives each unit
//! a directory of its own, `build/<pkg>/<unit>/`, holding its `fingerprint/`
//! and, in `out/`, what it built (#17762). A tree built by both holds both.
//!
//! Neither answer authorizes removing a worktree by itself. The `pr-<N>`
//! classifier uses [`has_untracked_user_work`] only to stop cargo's own files
//! in a proven build tree from *counting as* untracked user work; every other
//! gate (sentinel, processes, editable installs, PR state, grace, tracked
//! changes) still runs.
//!
//! Beside them sit the questions the reaper asks of any directory it is about
//! to remove by name, cargo's or not: does the worktree's index track a file
//! under it ([`tracks_files_under`]), and does it hold a Git repository of
//! its own, which the index cannot see ([`nested_repository`], #17654). For a
//! discovered root it also asks which repository owns the directory itself
//! ([`repository_owning`], #17688): a submodule's `target/` is tracked by the
//! submodule, and the worktree's index answers "nothing" for it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, DirEntry};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{is_build_tree_marker, BUILD_TREE_MARKERS};

/// Deepest build root discovery reports: `.loom/target-doctor-1` is depth 2.
const DISCOVERY_MAX_DEPTH: usize = 3;

/// Directory entries discovery visits before giving up (an unfound root is
/// simply kept, the safe direction).
const DISCOVERY_MAX_ENTRIES: usize = 50_000;

/// Never descended into: git metadata and the fixed-name dependency trees.
const DISCOVERY_SKIP: &[&str] = &[".git", "node_modules", ".venv"];

/// Regular files cargo writes at a target root; rustdoc's fingerprint only
/// once something was documented without `--target`.
const ROOT_FILES: &[&str] = &[
    "CACHEDIR.TAG",
    ".rustc_info.json",
    ".future-incompat-report.json",
    ".cargo-lock",
    ".package-cache",
    ".rustdoc_fingerprint.json",
];

/// Output directories cargo (or a cargo subcommand) owns at a target root.
/// Their shape is never questioned; what is inside them is never cargo's
/// ([`cargo_owned`]).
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

/// Regular files inside a profile directory with no extension to judge by:
/// the locks cargo takes in a profile it builds in.
const PROFILE_FILES: &[&str] = &[".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"];

/// Regular files cargo writes into a target-triple directory beside its
/// profile directories: its cache tag once anything is built for the triple,
/// and rustdoc's fingerprint once anything is documented for it.
const TRIPLE_FILES: &[&str] = &["CACHEDIR.TAG", ".rustdoc_fingerprint.json"];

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
/// that could point outside the worktree) with genuine cargo content.
fn has_regular_marker(dir: &Path) -> bool {
    BUILD_TREE_MARKERS.iter().any(|name| {
        let path = dir.join(name);
        fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
            && fs::read(&path).is_ok_and(|bytes| is_build_tree_marker(name, &bytes))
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
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(worktree.to_path_buf(), String::new(), 0)];
    let mut visited = 0usize;
    'walk: while let Some((dir, rel, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > DISCOVERY_MAX_ENTRIES {
                break 'walk;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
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
                if symlink_targets_build_tree(&path) {
                    found.push(BuildRoot {
                        rel: child_rel,
                        symlink: true,
                    });
                }
                continue;
            }
            if !file_type.is_dir() {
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

/// The real directories directly below `dir`: a symlink is not one, and a
/// directory that cannot be listed has none.
fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `dir` carries the directory cargo keeps a unit's fingerprint in,
/// where either layout puts it ([`Layout`]): `.fingerprint/` in `dir` itself,
/// or `build/<pkg>/<unit>/fingerprint/` below it. Every level must be a real
/// directory, so a symlink by any of these names proves nothing.
fn holds_fingerprint_dir(dir: &Path) -> bool {
    let real_dir = |path: &Path| fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    if real_dir(&dir.join(".fingerprint")) {
        return true;
    }
    let build = dir.join("build");
    real_dir(&build)
        && subdirectories(&build).into_iter().any(|package| {
            subdirectories(&package)
                .into_iter()
                .any(|unit| real_dir(&unit.join("fingerprint")))
        })
}

/// A cargo profile directory: it carries the directory cargo keeps a unit's
/// fingerprint in ([`holds_fingerprint_dir`]) and nothing but profile-shaped
/// entries.
fn is_profile_dir(dir: &Path) -> bool {
    holds_fingerprint_dir(dir)
        && fs::read_dir(dir)
            .is_ok_and(|mut entries| entries.all(|e| e.is_ok_and(|e| profile_entry_ok(&e))))
}

/// A target-triple directory (`x86_64-unknown-linux-gnu/`): non-empty, and
/// only profile directories, `doc/`, and cargo's own regular files
/// ([`TRIPLE_FILES`]) inside it. At least one of the directories must be
/// there: the files alone are a folder cargo tagged and nothing more.
fn is_triple_dir(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut any = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if file_type.is_file() {
            if !TRIPLE_FILES.contains(&entry.file_name().to_string_lossy().as_ref()) {
                return false;
            }
            continue;
        }
        any = true;
        let real_dir = file_type.is_dir();
        if !real_dir || !(entry.file_name() == "doc" || is_profile_dir(&entry.path())) {
            return false;
        }
    }
    any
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

/// What a file was when [`cargo_owned`] read it, checked again before the
/// file is removed: one saved over a cargo output after that is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    dev: u64,
    ino: u64,
    links: u64,
    len: u64,
}

impl FileIdentity {
    /// Whether `path` is still that file: a regular file with the same
    /// volume and inode as when it was read.
    pub fn is_still(&self, path: &Path) -> bool {
        fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.dev() == self.dev && meta.ino() == self.ino)
    }
}

/// Which files below a build root are cargo's ([`cargo_owned`]).
#[derive(Debug, Default)]
pub struct Ownership {
    /// The files cargo's records account for, root-relative.
    cargo: BTreeMap<PathBuf, FileIdentity>,
    /// Every other entry below the root: a file no record accounts for, a
    /// symlink, a socket.
    unclaimed: BTreeSet<PathBuf>,
    /// The directories that held a cargo file, deepest first.
    emptied: Vec<PathBuf>,
}

impl Ownership {
    /// Whether nothing below the root is anyone else's, so the whole root
    /// may go.
    #[must_use]
    pub fn everything_is_cargo(&self) -> bool {
        self.unclaimed.is_empty()
    }

    /// Whether cargo's records account for the root-relative file `rel`.
    #[must_use]
    pub fn accounts_for(&self, rel: &Path) -> bool {
        self.cargo.contains_key(rel)
    }

    /// The cargo files, root-relative, with what each was when read.
    pub fn cargo_files(&self) -> impl Iterator<Item = (&Path, FileIdentity)> {
        self.cargo.iter().map(|(path, id)| (path.as_path(), *id))
    }

    /// Bytes in the cargo files.
    #[must_use]
    pub fn cargo_bytes(&self) -> u64 {
        self.cargo.values().map(|id| id.len).sum()
    }

    /// The entries no record accounts for, root-relative.
    pub fn unclaimed(&self) -> impl Iterator<Item = &Path> {
        self.unclaimed.iter().map(PathBuf::as_path)
    }

    /// The directories that held cargo files, deepest first: each is
    /// cargo's own once nothing else is left in it.
    pub fn emptied_directories(&self) -> &[PathBuf] {
        &self.emptied
    }
}

/// Every entry below a root, once, without following a symlink.
#[derive(Debug, Default)]
struct Walk {
    files: BTreeMap<PathBuf, FileIdentity>,
    directories: BTreeSet<PathBuf>,
    others: BTreeSet<PathBuf>,
}

/// The walk sets no bound of its own, for the reason [`nested_repository`]
/// gives: a bound would leave exactly the largest directories for good.
fn walk(root: &Path) -> Result<Walk, String> {
    let mut walk = Walk::default();
    let mut stack = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
        let unlisted = |e: io::Error| format!("cannot list {}: {e}", rel.display());
        for entry in fs::read_dir(&dir).map_err(unlisted)? {
            let entry = entry.map_err(unlisted)?;
            let child = rel.join(entry.file_name());
            let unreadable = |e: io::Error| format!("cannot read {}: {e}", child.display());
            let file_type = entry.file_type().map_err(unreadable)?;
            if file_type.is_dir() {
                stack.push((dir.join(entry.file_name()), child.clone()));
                walk.directories.insert(child);
            } else if file_type.is_file() {
                let meta = entry.metadata().map_err(unreadable)?;
                walk.files.insert(
                    child,
                    FileIdentity {
                        dev: meta.dev(),
                        ino: meta.ino(),
                        links: meta.nlink(),
                        len: meta.len(),
                    },
                );
            } else {
                walk.others.insert(child);
            }
        }
    }
    Ok(walk)
}

/// The profile directories of a proven root: `debug/`, `release/`, a custom
/// one, and each of those below a target-triple directory. A directory that
/// carries the fingerprint directory of a unit no deeper than that is one,
/// in either layout ([`holds_fingerprint_dir`]).
fn profile_directories<'a>(root: &Path, directories: &'a BTreeSet<PathBuf>) -> Vec<&'a Path> {
    directories
        .iter()
        .map(PathBuf::as_path)
        .filter(|dir| dir.components().count() <= 2)
        .filter(|dir| holds_fingerprint_dir(&root.join(dir)))
        .collect()
}

/// The target-triple directories among `profiles`: the parents of the
/// profile directories that lie below one.
fn triple_directories<'a>(profiles: &[&'a Path]) -> BTreeSet<&'a Path> {
    profiles
        .iter()
        .filter_map(|profile| profile.parent())
        .filter(|triple| triple.components().count() == 1)
        .collect()
}

/// Whether every component of `rel` is an ordinary name, so that joined to
/// the root it stays inside it.
fn is_enclosed(rel: &Path) -> bool {
    !rel.as_os_str().is_empty()
        && rel
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// A fingerprint record (`<stem>.json` in a unit's `.fingerprint/`
/// directory): an object with cargo's `rustc` hash and its `local` list.
fn fingerprint(path: &Path) -> Option<serde_json::Value> {
    let json: serde_json::Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (json.is_object() && json.get("rustc").is_some() && json.get("local").is_some()).then_some(json)
}

/// The root-relative paths a fingerprint names: a unit's dep-info copy
/// (`CheckDepInfo`) or a build script's output log (`RerunIfChanged`).
fn fingerprint_paths(json: &serde_json::Value) -> impl Iterator<Item = &Path> {
    fn named(entry: &serde_json::Value) -> Option<&str> {
        let (kind, value) = entry.as_object()?.iter().next()?;
        let field = match kind.as_str() {
            "CheckDepInfo" => "dep_info",
            "RerunIfChanged" => "output",
            _ => return None,
        };
        value.get(field)?.as_str()
    }
    json.get("local")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(named)
        .map(Path::new)
        .filter(|rel| is_enclosed(rel))
}

/// The files a dep-info record names as outputs: the targets of each rule
/// that has prerequisites. A rule without any is a source file's own entry
/// (`src/lib.rs:`), not an output.
fn dep_info_outputs(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .map(|line| line.trim_end_matches('\r'))
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .filter_map(|line| line.split_once(':'))
                .filter(|(_, prerequisites)| !prerequisites.trim().is_empty())
                .flat_map(|(targets, _)| targets.split_whitespace())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Which files below the build root `dir` are cargo's, or why that cannot
/// be said.
///
/// Ask it of a root that passed [`prove_build_tree`]. The shape says where
/// cargo's output may lie; it does not say which files there are cargo's
/// (#17652). Only cargo's own records in the same tree say that, in either
/// layout a profile is written in ([`Layout`]):
///
/// - the root files, the profile lock files and the files beside a triple's
///   profiles, by name;
/// - in a unit's fingerprint directory, the files of each `<stem>.json`
///   fingerprint: the record and its hash, its dep-info, output and link
///   companions, the unit's `invoked.timestamp`, and the files its `local`
///   entries name;
/// - a build script's run directory when the same unit has a
///   `run-build-script-*` fingerprint: its four files of cargo's own;
/// - a dep-info record (a `.d` file where cargo puts compiler output): the
///   rule targets it names that are files in this tree;
/// - a hard link to any of those in a directory cargo uplifts into.
///
/// Nothing else is cargo's. A build script's `OUT_DIR` files, `incremental/`,
/// `doc/` and `tmp/` are output no record lists, and a file a person saved
/// into any of cargo's directories looks exactly like those. All of them
/// stay.
///
/// A target is followed to this tree and nowhere else: a path that is not
/// absolute, leaves the root, is a symlink or names no file accounts for
/// nothing, and a record that cannot be read accounts for nothing. An
/// unreadable directory is an error, since what is in it is unknown.
///
/// # Errors
///
/// The root cannot be resolved or a directory below it cannot be listed or
/// read. Callers keep the root: nothing was decided.
pub fn cargo_owned(dir: &Path) -> Result<Ownership, String> {
    let root = dir
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", dir.display()))?;
    let walk = walk(&root)?;
    let mut claimed = BTreeSet::new();

    for name in ROOT_FILES {
        claimed.insert(PathBuf::from(*name));
    }
    let profiles = profile_directories(&root, &walk.directories);
    for profile in &profiles {
        claim_profile(&root, profile, &walk, &mut claimed);
    }
    for triple in triple_directories(&profiles) {
        for name in TRIPLE_FILES {
            claimed.insert(triple.join(name));
        }
    }

    let mut ownership = Ownership::default();
    let mut emptied = BTreeSet::new();
    for (rel, id) in walk.files {
        if claimed.contains(&rel) {
            for dir in rel.ancestors().skip(1) {
                emptied.insert(dir.to_path_buf());
            }
            ownership.cargo.insert(rel, id);
        } else {
            ownership.unclaimed.insert(rel);
        }
    }
    ownership.unclaimed.extend(walk.others);
    let mut emptied: Vec<PathBuf> = emptied.into_iter().collect();
    emptied.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    ownership.emptied = emptied;
    Ok(ownership)
}

/// Where cargo puts a profile's compiler output and where it uplifts copies
/// to: the profile directory, `deps/`, `examples/`, each directory directly
/// below `build/`, and the `out/` of each unit cargo 1.100 built in this
/// profile (`built`). An `out/` below one of the others is a build script's
/// `OUT_DIR`, which is not included.
fn artifact_directories(
    profile: &Path,
    directories: &BTreeSet<PathBuf>,
    built: &BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    let build = profile.join("build");
    [
        profile.to_path_buf(),
        profile.join("deps"),
        profile.join("examples"),
    ]
    .into_iter()
    .chain(
        directories
            .iter()
            .filter(|dir| dir.parent() == Some(build.as_path()))
            .cloned(),
    )
    .chain(built.iter().map(|unit| unit.join("out")))
    .collect()
}

/// The file in this tree that a record's target names, if it is one.
fn resolves_to(root: &Path, walk: &Walk, target: &str) -> Option<PathBuf> {
    let path = Path::new(target);
    if !path.is_absolute() || !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let rel = fs::canonicalize(path)
        .ok()?
        .strip_prefix(root)
        .ok()?
        .to_path_buf();
    walk.files.contains_key(&rel).then_some(rel)
}

/// Which of its two layouts cargo laid a unit out in, told from where below
/// the profile its fingerprint record lies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// The pinned toolchain's: every unit's fingerprint files in
    /// `.fingerprint/<unit>/`, what it built in `deps/`, and a build script's
    /// run records in `build/<unit>/`, the script's output log among them.
    Pinned,
    /// Cargo 1.100's (#17762): a unit's whole directory is `build/<pkg>/<unit>/`,
    /// holding its `fingerprint/`, what it built in `out/`, and a build
    /// script's run records in `run/`, where the log is its `stdout`.
    PerUnit,
}

impl Layout {
    /// Which layout the fingerprint record `rel` was read from, when it lies
    /// where either puts one below `profile`.
    fn of(profile: &Path, rel: &Path) -> Option<Self> {
        let fingerprints = rel.parent()?;
        if fingerprints.parent() == Some(profile.join(".fingerprint").as_path()) {
            return Some(Self::Pinned);
        }
        // `build/<pkg>/<unit>/fingerprint`
        let build = profile.join("build");
        let depth = profile.components().count() + 4;
        (fingerprints
            .file_name()
            .is_some_and(|name| name == "fingerprint")
            && fingerprints.components().count() == depth
            && fingerprints.starts_with(build))
        .then_some(Self::PerUnit)
    }

    /// The directory a build script's run records sit in for a unit whose
    /// fingerprint files are in `fingerprints`, and the name cargo gives the
    /// script's output log there.
    fn run_directory(self, profile: &Path, fingerprints: &Path) -> (PathBuf, &'static str) {
        match self {
            Self::Pinned => (
                profile
                    .join("build")
                    .join(fingerprints.file_name().unwrap_or_default()),
                "output",
            ),
            Self::PerUnit => (fingerprints.parent().unwrap_or(Path::new("")).join("run"), "stdout"),
        }
    }

    /// The unit's own directory, whose `out/` holds what the unit built:
    /// cargo 1.100's layout only.
    fn directory(self, fingerprints: &Path) -> Option<&Path> {
        if self == Self::PerUnit {
            fingerprints.parent()
        } else {
            None
        }
    }
}

fn claim_profile(root: &Path, profile: &Path, walk: &Walk, claimed: &mut BTreeSet<PathBuf>) {
    let mut claim = |rel: PathBuf| {
        if walk.files.contains_key(&rel) {
            claimed.insert(rel);
        }
    };

    for name in PROFILE_FILES {
        claim(profile.join(name));
    }

    // Each unit's fingerprint record, the layout its place says, and the
    // record itself.
    let records: Vec<(PathBuf, Layout, serde_json::Value)> = walk
        .files
        .keys()
        .filter(|rel| rel.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|rel| {
            Some((rel.clone(), Layout::of(profile, rel)?, fingerprint(&root.join(rel))?))
        })
        .collect();

    // The units cargo 1.100 built in this profile, and those of them that
    // are a build script's run, whose `out/` is the script's `OUT_DIR`.
    let mut built: BTreeSet<PathBuf> = BTreeSet::new();
    let mut runs_script: BTreeSet<PathBuf> = BTreeSet::new();

    for (rel, layout, json) in &records {
        let fingerprints = rel.parent().unwrap_or(Path::new(""));
        let stem = rel.file_stem().unwrap_or_default().to_string_lossy();
        claim(fingerprints.join("invoked.timestamp"));
        for name in [stem.to_string(), format!("{stem}.json")] {
            claim(fingerprints.join(name));
        }
        for prefix in ["dep-", "output-", "link-"] {
            claim(fingerprints.join(format!("{prefix}{stem}")));
        }
        for named in fingerprint_paths(json) {
            claim(named.to_path_buf());
        }
        let runs = stem.starts_with("run-build-script-");
        if runs {
            let (run, log) = layout.run_directory(profile, fingerprints);
            for name in ["invoked.timestamp", log, "stderr", "root-output"] {
                claim(run.join(name));
            }
        }
        if let Some(unit) = layout.directory(fingerprints) {
            built.insert(unit.to_path_buf());
            if runs {
                runs_script.insert(unit.to_path_buf());
            }
        }
    }
    built.retain(|unit| !runs_script.contains(unit));

    let artifacts = artifact_directories(profile, &walk.directories, &built);
    let in_artifact_directory = |rel: &Path| {
        rel.parent()
            .is_some_and(|parent| artifacts.iter().any(|dir| dir == parent))
    };

    let records: Vec<PathBuf> = walk
        .files
        .keys()
        .filter(|rel| rel.extension().is_some_and(|ext| ext == "d") && in_artifact_directory(rel))
        .cloned()
        .collect();
    for rel in records {
        let named: Vec<PathBuf> = dep_info_outputs(&root.join(&rel))
            .iter()
            .filter_map(|target| resolves_to(root, walk, target))
            .filter(|target| in_artifact_directory(target))
            .collect();
        if !named.is_empty() {
            claimed.insert(rel);
            claimed.extend(named);
        }
    }

    let linked: BTreeSet<(u64, u64)> = walk
        .files
        .iter()
        .filter(|(rel, id)| id.links >= 2 && claimed.contains(*rel) && in_artifact_directory(rel))
        .map(|(_, id)| (id.dev, id.ino))
        .collect();
    for (rel, id) in &walk.files {
        if id.links >= 2 && in_artifact_directory(rel) && linked.contains(&(id.dev, id.ino)) {
            claimed.insert(rel.clone());
        }
    }
}

/// Run `git` so that it answers for the directory it was pointed at, not for
/// the one a surrounding process named.
///
/// Every `GIT_*` variable is dropped rather than passed on, whether the
/// environment holds it or the command sets it (#17688). A daemon started
/// from a hook or a wrapper holds that process's repository settings, and
/// each of these makes a directory the worktree tracks list as empty:
/// `GIT_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE` point Git at another
/// repository or index, and `GIT_LITERAL_PATHSPECS` and its relatives turn
/// the `:(literal,top)` magic of a pathspec into a literal name.
fn git_output(command: &mut Command) -> io::Result<std::process::Output> {
    let is_git = |name: &std::ffi::OsStr| name.to_string_lossy().starts_with("GIT_");
    let set: Vec<_> = command
        .get_envs()
        .filter(|(name, _)| is_git(name))
        .map(|(name, _)| name.to_os_string())
        .collect();
    let inherited: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| is_git(name.as_os_str()))
        .map(|(name, _)| name)
        .collect();
    for name in set.into_iter().chain(inherited) {
        command.env_remove(name);
    }
    command.output()
}

/// Git's first line of complaint, for a reason an operator can act on.
fn first_line(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes)
        .unwrap_or_default()
        .lines()
        .find(|line| !line.trim().is_empty())
        .map_or("", |line| line.trim())
}

/// `Some(true)` when git tracks any file under `rel`, `Some(false)` when it
/// tracks none, `None` when git cannot answer (callers keep the directory).
///
/// This is the worktree's index answering. It speaks for `rel` only once
/// [`repository_owning`] says the worktree's own repository owns it.
#[must_use]
pub fn tracks_files_under(worktree: &Path, rel: &str) -> Option<bool> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(worktree)
        .args(["ls-files", "-z", "--"])
        .arg(format!(":(literal,top){rel}"));
    let out = git_output(&mut command).ok()?;
    out.status.success().then_some(!out.stdout.is_empty())
}

/// Which repository's index speaks for the files under the directory `rel`
/// of `worktree` (#17688).
///
/// The worktree's index says nothing about a directory another repository
/// owns, a submodule checkout or an ordinary clone alike, so
/// [`tracks_files_under`] answers "tracks none" for files that repository
/// tracks and edits. Git is therefore asked first which repository owns
/// `rel`'s parent directory, and it answers for the worktree alone only
/// when the directory sits inside the worktree's own checkout:
///
/// - `Ok(None)`: the worktree's own repository, and no submodule without a
///   checkout on the way to `rel`.
/// - `Ok(Some(top))`: the repository whose top level is `top` owns it, named
///   relative to the worktree when it lies inside it.
/// - `Err(why)`: no answer, so no index is known to speak for its files.
///
/// A submodule whose checkout is gone (`vendor/.git` deleted) resolves to
/// the worktree again, exactly as an ordinary directory does. What is left
/// of it is the worktree's index entry for `vendor`, mode `160000`, so that
/// is looked for once Git names the worktree itself. Nothing is done with
/// the submodule's own repository: whether it tracks or reports anything
/// under the directory is not asked, and the directory is kept.
///
/// # Errors
///
/// Git cannot run or cannot answer: a `.git` file that points nowhere, a
/// damaged index, or a submodule on the way to `rel` with no checkout here.
pub fn repository_owning(worktree: &Path, rel: &str) -> Result<Option<String>, String> {
    let parent = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
    let named = if parent.is_empty() {
        "the worktree"
    } else {
        parent
    };
    let mut command = Command::new("git");
    command.arg("-C").arg(worktree.join(parent)).args([
        "rev-parse",
        "--show-toplevel",
        "--show-prefix",
    ]);
    let out = git_output(&mut command).map_err(|e| format!("git cannot run in {named}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git cannot say which repository owns {named}: {}",
            first_line(&out.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let top = lines.next().unwrap_or("");
    let prefix = lines.next().unwrap_or("");
    // `--show-prefix` is the parent's own path from the worktree's top level
    // (`a/b/` for `a/b`, empty at the top) only when the worktree owns it.
    if prefix.trim_end_matches('/') != parent {
        let top = Path::new(top)
            .strip_prefix(worktree)
            .map_or_else(|_| top.to_string(), |top| top.to_string_lossy().into_owned());
        return Ok(Some(top));
    }

    // The directories on the way down to `rel`, nearest first.
    let mut on_the_way = Vec::new();
    let mut dir = parent;
    while !dir.is_empty() {
        on_the_way.push(dir);
        dir = dir.rsplit_once('/').map_or("", |(up, _)| up);
    }
    if on_the_way.is_empty() {
        return Ok(None);
    }
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(worktree)
        .args(["ls-files", "--stage", "-z", "--"]);
    for dir in &on_the_way {
        command.arg(format!(":(literal,top){dir}"));
    }
    let out =
        git_output(&mut command).map_err(|e| format!("git cannot run in the worktree: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git cannot say whether a submodule lies on the way to {rel}: {}",
            first_line(&out.stderr)
        ));
    }
    // `<mode> <object> <stage>\t<path>`
    for record in out
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let record = String::from_utf8_lossy(record);
        if record.starts_with("160000 ") {
            let path = record.split_once('\t').map_or(rel, |(_, path)| path);
            return Err(format!(
                "{path} is a submodule in the worktree's index (mode 160000) but has no checkout here"
            ));
        }
    }
    Ok(None)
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
/// nor cargo's own files inside a proven, untracked-only cargo build tree
/// ([`cargo_owned`]).
///
/// The `pr-<N>` twin of [`crate::worktree_ops::safety::has_untracked_files`]
/// (#11193). The marked directory a file lies in must pass [`prove_build_tree`]
/// and be untracked, and the file itself must be one cargo's records account
/// for (#17652): a `.rs` beside a valid `CACHEDIR.TAG`, a truncated
/// signature, a symlink, or a note saved into `deps/`, `doc/` or
/// `build/<pkg>/out/` each still counts as user work. A `git` failure reports
/// `false`, the same fail-toward-proceed convention (and the same bounding
/// gates) as `has_untracked_files`.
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
    let mut owned: HashMap<String, Ownership> = HashMap::new();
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
        let ownership = owned
            .entry(root.to_string())
            .or_insert_with(|| cargo_owned(&worktree.join(root)).unwrap_or_default());
        if !ownership.accounts_for(Path::new(&path[root.len() + 1..])) {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "build_tree_tests.rs"]
pub(crate) mod tests;
