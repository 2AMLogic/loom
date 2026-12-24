//! The kept-worktree artifact reclaim engine: `target/`, `node_modules/`,
//! `.venv/`, `coverage/` removed from `issue-<N>` / `pr-<N>` worktrees that
//! are kept on disk but idle (#5187, #5939, #8116; reworked by #11071).
//!
//! # Two phases
//!
//! [`collect`] walks one class of worktree under one repo root and decides,
//! per worktree, whether its build artifacts may go: the shared removal
//! classifier ([`crate::worktree_ops::clean::classify_worktree`] or its
//! `pr-<N>` twin) and #8116's activity gate decide for the worktree, then
//! each artifact directory is vetted on its own (a real directory, not a
//! symlink at any level, inside the worktree, owned by this user). It
//! measures every artifact directory it finds, kept or not.
//!
//! A fixed-name directory stays if Git lists tracked or non-ignored untracked
//! files there, or cannot complete the query. Both phases check the directory
//! itself, independently of changes elsewhere in the worktree. This also
//! applies to a fixed-name `target/` with a valid Cargo layout (#17671).
//!
//! Besides the fixed names, [`collect`] reclaims agent-chosen cargo target
//! directories at any name (`.loom-target/`, `.loom/target-doctor-<N>/`,
//! #11193): discovered by content ([`build_tree::discover_build_roots`]) and
//! reclaimed only once [`build_tree::prove_build_tree`] shows they are laid
//! out as a cargo target root, they hold no repository of their own, the
//! worktree's own repository owns them (#17688) and git tracks nothing under
//! them. A symlinked, foreign, escaping, mixed-content or tracked root is
//! kept with its reason. What goes from one that passes is cargo's own files
//! and nothing else (#17652): a file saved into the root that cargo's
//! records do not account for stays, with the directories it is in.
//!
//! [`remove`] takes the candidates from any number of [`collect`] calls,
//! largest first, and asks a stop condition before each one. The stop is
//! judged **per volume** (filesystem, `st_dev`): once it fires for a
//! candidate, every later candidate on that volume is deferred, and
//! candidates on other volumes carry on. The scheduled tier never stops; the
//! below-floor eager tier stops on each volume as soon as that volume's free
//! space is back above the floor ([`reclaim_idle_targets_below_floor`]), so a
//! healthy volume neither loses its caches nor blocks a pressured one. Just
//! before a directory is removed it must not be backing a running program
//! (#6127's [`ProtectedArtifact`] guard) and nothing may hold a file open
//! under it ([`crate::target_orphan_reclaim::production_open_handles`],
//! which refuses when it cannot look).
//!
//! # Nested Git repositories (#17654)
//!
//! The worktree's index says nothing about a separate repository inside a
//! fixed-name directory. Even an entirely ignored directory can contain a
//! nested checkout, a linked worktree or a bare repository. [`collect`] walks each
//! fixed-name directory for Git metadata ([`build_tree::nested_repository`])
//! and keeps the whole directory when it finds any, or when the walk cannot
//! finish. A discovered Cargo root inside that directory shares the parent's
//! decision. Discovery and removal both check this membership against the
//! current directories. An inconclusive lookup keeps the discovered root.
//! [`remove`] repeats the scan for each fixed-name candidate before
//! its final process and open-handle probes, including on dry runs. The
//! pathname must still identify the scanned directory after the probes.
//!
//! A literal fixed-name prefix covers its descendants across directory
//! replacements. For other spellings the reaper compares filesystem identities,
//! so `Target/cargo` stays covered when the volume resolves `target` to
//! `Target`. The scan looks up `.git`, or `HEAD` with `objects` or `commondir`,
//! the same way Git does. On a case-insensitive volume it also finds a
//! gitfile stored as `.GiT`.
//!
//! Every such directory is kept, including one whose repository is nobody's
//! work: a dependency's fixture, a tool's cache clone, or a test fixture left
//! under `target/tmp/` by a killed test process (this repository's
//! `sandbox_exec_cli` tests make one there). Nothing on disk tells those from
//! work. That fixture is a repository with a commit, its own config and a
//! linked worktree, which is also what a repository a person keeps only
//! locally looks like, and neither has a remote its commits could be checked
//! against. A wrong guess one way destroys commits and edits that exist
//! nowhere else; the other way costs disk that can still be had back. The
//! directory is kept on every pass, the below-floor one included, until the
//! repository is gone or the worktree itself is removed, and each pass logs
//! it at `info` with its bytes and the repository's path, which is how an
//! operator finds one worth deleting by hand.
//!
//! Cargo targets outside fixed-name directories use [`build_tree::prove_build_tree`]
//! to tell a cargo target root from anything else, and
//! [`build_tree::cargo_owned`] to tell cargo's files in it from anyone else's
//! (#17652). A discovered root gets the same walk as a fixed-name directory,
//! in [`collect`] and again in [`remove`].
//!
//! # Another repository's directory (#17688)
//!
//! Discovery walks into every directory of the worktree but asks only the
//! worktree about what it finds. A Cargo tree inside a submodule's checkout,
//! or inside an ordinary clone the worktree's index never lists, is tracked
//! by that other repository, and the worktree's index answers "nothing" for
//! it. So a discovered root is removed only when the worktree's own
//! repository owns it ([`build_tree::repository_owning`]). Git names the
//! repository that owns the root's parent directory; another repository, a
//! submodule whose checkout is gone (its entry in the worktree's index has
//! mode `160000`), or a `.git` that points nowhere each keep the root with a
//! reason. A submodule's build tree is not freed even when the submodule
//! itself would confirm it is disposable: that is not asked.
//!
//! # Logging (#11071)
//!
//! Every removal logs `category=worktree_target_idle` with the worktree,
//! the directory and its bytes. Every artifact directory left in place logs
//! why, with its bytes, at `info` when it holds anything. Until #11071 the
//! skip reasons were `debug`, so a 31-hour stretch in which every kept
//! worktree on loom-worker-1 was skipped left no trace in the daemon log.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, io};

use chrono::Utc;

use crate::generated_artifact::build_tree::{self, BuildRoot};

use crate::fs_util::tree_size_bytes;
use crate::target_orphan_reclaim::{
    current_euid, owned_by_us, production_open_handles, vet_path_inside,
};
use crate::worktree_activity::{reclaim_skip_reason, resolve_activity_window};
use crate::worktree_ops::clean::{self, PrStatus, ProtectedArtifact, WorktreeDecision};
use crate::worktree_ops::safety::{find_processes_executing_within, LiveExecutable};

/// The category every removal log line carries, so #10985 can attribute it.
pub const CATEGORY: &str = "worktree_target_idle";

/// One artifact directory inside one kept worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactDir {
    /// `"issue"` or `"pr"`.
    pub class: &'static str,
    /// The worktree's issue or PR number.
    pub num: u32,
    /// The worktree root.
    pub worktree: PathBuf,
    /// Worktree-relative directory path, e.g. `"target"` or (#11193) a
    /// discovered `".loom/target-doctor-7"`.
    pub name: String,
    /// Bytes under it, not following symlinks (0 for a symlink).
    pub bytes: u64,
}

impl ArtifactDir {
    /// The directory itself.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.worktree.join(&self.name)
    }

    fn label(&self) -> String {
        format!("{}-{}/{}", self.class, self.num, self.name)
    }
}

/// What one artifact-reclaim pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReclaimReport {
    /// Worktree directories of the pass's class examined.
    pub scanned: usize,
    /// Worktree number -> artifact directory names removed (or, on a dry
    /// run, that would be), for worktrees that had at least one.
    pub reclaimed: Vec<(u32, Vec<String>)>,
    /// Worktrees left untouched as a whole, with why.
    pub skipped: Vec<(u32, String)>,
    /// Every artifact directory removed (or that would be), with its bytes.
    pub removed: Vec<ArtifactDir>,
    /// Artifact directories left in place, with why: their worktree was
    /// skipped, or the directory itself failed a gate.
    pub kept: Vec<(ArtifactDir, String)>,
    /// Eligible directories not removed because the stop condition fired
    /// for their volume, each with that volume's reason.
    pub deferred: Vec<(ArtifactDir, String)>,
    /// The first stop reason, when the stop condition fired on any volume.
    pub stopped: Option<String>,
    /// Eligible directories whose removal failed.
    pub failed: Vec<(ArtifactDir, String)>,
    /// `removed` lists what would be removed; nothing was.
    pub dry_run: bool,
}

impl ReclaimReport {
    /// A compact one-line summary for the daemon log.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "scanned={} reclaimed={} skipped={}",
            self.scanned,
            self.reclaimed.len(),
            self.skipped.len()
        )
    }

    /// Bytes removed (or, on a dry run, that would be).
    #[must_use]
    pub fn bytes_freed(&self) -> u64 {
        self.removed.iter().map(|a| a.bytes).sum()
    }

    /// Bytes still held by artifact directories this pass kept or deferred.
    #[must_use]
    pub fn bytes_kept(&self) -> u64 {
        self.kept.iter().map(|(a, _)| a.bytes).sum::<u64>()
            + self.deferred.iter().map(|(a, _)| a.bytes).sum::<u64>()
    }

    /// [`Self::summary`] plus bytes and the per-directory counts.
    #[must_use]
    pub fn detail(&self) -> String {
        format!(
            "{} removed_dirs={} bytes_freed={} kept_dirs={} deferred_dirs={} bytes_kept={} \
             failed={}",
            self.summary(),
            self.removed.len(),
            self.bytes_freed(),
            self.kept.len(),
            self.deferred.len(),
            self.bytes_kept(),
            self.failed.len()
        )
    }

    /// Fold another pass's report into this one (the cross-root eager pass).
    pub fn absorb(&mut self, other: Self) {
        self.scanned += other.scanned;
        self.reclaimed.extend(other.reclaimed);
        self.skipped.extend(other.skipped);
        self.removed.extend(other.removed);
        self.kept.extend(other.kept);
        self.deferred.extend(other.deferred);
        self.failed.extend(other.failed);
        self.stopped = self.stopped.take().or(other.stopped);
        self.dry_run |= other.dry_run;
    }
}

/// The two process probes [`remove`] applies to a directory just before
/// removing it, injected so tests need no real process table.
pub struct ArtifactProbes<'a> {
    /// `Some(true)` something holds a file open under the path, `Some(false)`
    /// nothing does, `None` the probe could not look (kept).
    pub open_handles: &'a dyn Fn(&Path) -> Option<bool>,
    /// Processes whose executable image lives under the path (#6127).
    pub executing_within: &'a dyn Fn(&Path) -> Vec<LiveExecutable>,
    /// The volume (filesystem device id) holding a worktree, so the stop
    /// condition is judged per volume; `None` when it cannot be read, in
    /// which case that candidate is judged on its own.
    pub volume: &'a dyn Fn(&Path) -> Option<u64>,
    /// This process's effective uid: a directory owned by anyone else is kept.
    pub euid: u32,
}

/// The production [`ArtifactProbes`].
#[must_use]
pub fn production_artifact_probes() -> ArtifactProbes<'static> {
    ArtifactProbes {
        open_handles: &production_open_handles,
        executing_within: &find_processes_executing_within,
        volume: &volume_of,
        euid: current_euid(),
    }
}

/// The device id of the filesystem holding `path`.
#[must_use]
pub fn volume_of(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// One naming class of worktree and the classifier that decides for it.
pub struct WorktreeClass<'a> {
    /// `"issue"` or `"pr"`, as in the directory name.
    pub prefix: &'static str,
    /// Parses a directory name into the worktree's number.
    pub parse_name: &'a dyn Fn(&str) -> Option<u32>,
    /// The shared removal classifier, so "in use" never drifts from the
    /// removal pass's definition.
    pub classify: &'a dyn Fn(&Path, u32) -> WorktreeDecision,
}

fn fixed_artifact_names() -> impl Iterator<Item = &'static str> {
    crate::worktree_ops::orphan_recovery::BUILD_ARTIFACT_PATTERNS
        .iter()
        .map(|p| p.trim_end_matches('/'))
}

/// The artifact directories present at the top of `worktree`: a directory,
/// or a symlink (reported so it can be kept with a reason). A regular file
/// that shares a pattern name (`Cargo.lock`) is never one.
fn artifact_dirs(worktree: &Path) -> Vec<(String, PathBuf, std::fs::Metadata)> {
    fixed_artifact_names()
        .filter_map(|name| {
            let path = worktree.join(name);
            let meta = std::fs::symlink_metadata(&path).ok()?;
            (meta.is_dir() || meta.file_type().is_symlink()).then(|| (name.to_string(), path, meta))
        })
        .collect()
}

fn identity_and_ctime(m: fs::Metadata) -> (u64, u64, i64, i64) {
    (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())
}

/// The fixed-name directory that owns this Cargo root's reclaim decision, if
/// any. A literal fixed prefix stays covered across directory replacements.
/// For aliases, compare filesystem identities and change times. Recheck the
/// observed ancestors, including the worktree where the fixed names live,
/// before accepting a negative answer.
fn fixed_ancestor(worktree: &Path, rel: &str) -> io::Result<Option<&'static str>> {
    let rel = Path::new(rel);
    if let Some(name) = fixed_artifact_names().find(|name| rel.starts_with(name)) {
        return Ok(Some(name));
    }

    let stamp = |path: &Path| fs::symlink_metadata(path).map(identity_and_ctime);
    let mut ancestors = Vec::new();
    for ancestor in rel.ancestors() {
        let path = worktree.join(ancestor);
        ancestors.push((stamp(&path)?, path));
    }
    for name in fixed_artifact_names() {
        match stamp(&worktree.join(name)) {
            Ok(fixed) if ancestors.iter().any(|(seen, _)| *seen == fixed) => return Ok(Some(name)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    for (before, path) in ancestors {
        if stamp(&path)? != before {
            return Err(io::Error::other(format!(
                "{} changed during the fixed-name lookup",
                path.display()
            )));
        }
    }
    Ok(None)
}

/// Why a discovered build root must stay, or `None` when it may go.
fn build_root_keep_reason(worktree: &Path, root: &BuildRoot, euid: u32) -> Option<String> {
    if root.symlink {
        return Some("symlinked cargo build root: never followed".to_string());
    }
    build_root_directory_keep_reason(worktree, &root.rel, euid)
}

/// Why the discovered build root `worktree/rel` must stay whole, or `None`
/// when the pass may take cargo's files from it: it must be a real directory
/// (no symlink at any level) inside the worktree, owned by this user, laid
/// out as a cargo target root, free of a repository of its own, owned by the
/// worktree's own repository, and untracked. Which of its files are cargo's
/// is decided at removal ([`check_removal`]), so a file saved meanwhile is
/// seen. [`remove`] asks again before it takes anything.
fn build_root_directory_keep_reason(worktree: &Path, rel: &str, euid: u32) -> Option<String> {
    let path = worktree.join(rel);
    if let Err(why) = vet_path_inside(worktree, &path) {
        return Some(format!("not reclaimed: {why}"));
    }
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) => return Some(format!("cannot stat: {e}")),
    };
    if !owned_by_us(meta.uid(), euid) {
        return Some(format!("owned by uid {}, not this daemon's", meta.uid()));
    }
    if let Err(why) = build_tree::prove_build_tree(&path) {
        return Some(format!("not a proven cargo build tree: {why}"));
    }
    if let Some(why) = nested_repository_keep_reason(worktree, rel) {
        return Some(why);
    }
    match build_tree::repository_owning(worktree, rel) {
        Ok(None) => {}
        Ok(Some(top)) => {
            return Some(format!(
                "belongs to the repository at {top}, not the worktree: the worktree's index says nothing about its files"
            ));
        }
        Err(why) => {
            return Some(format!(
                "cannot determine which repository owns it ({why}): not proven build output"
            ));
        }
    }
    match build_tree::tracks_files_under(worktree, rel) {
        Some(false) => None,
        Some(true) => Some("git tracks files under it: not build output".to_string()),
        None => Some("git cannot list tracked files under it: not proven build output".to_string()),
    }
}

/// Check the outer worktree even when the candidate contains Git metadata or
/// the worktree's own .git file is broken. Scope the query to the physical
/// directory (`.`, including a different spelling on a case-folding volume)
/// and its fixed name in the index (which may itself be a tracked entry).
fn git_files_keep_reason(worktree: &Path, name: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .current_dir(worktree.join(name))
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args(["--git-dir=../.git", "--work-tree=..", "--literal-pathspecs"])
        .args([
            "ls-files",
            "-t",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
            "--",
            ".",
        ])
        .arg(format!("../{name}"))
        .output();
    // Git can warn about an unreadable directory and still exit successfully.
    let Ok(out) = out else {
        return Some("git cannot run to list files under it".into());
    };
    if !out.status.success() || !out.stderr.is_empty() {
        return Some("git cannot reliably list tracked and untracked files under it".into());
    }
    match out.stdout.first() {
        None => None,
        Some(b'?') => Some("contains non-ignored untracked files".into()),
        Some(_) => Some("git tracks files under it: not build output".into()),
    }
}

/// Preserve nested repositories (including ignored ones) and explain which
/// repository was found.
fn nested_repository_keep_reason(worktree: &Path, rel: &str) -> Option<String> {
    match build_tree::nested_repository(worktree, rel) {
        Ok(None) => None,
        Ok(Some(found)) => Some(format!(
            "holds a nested Git repository at {found}: its work may exist nowhere else"
        )),
        Err(why) => Some(format!(
            "nested Git repository check incomplete ({why}): not proven free of one"
        )),
    }
}

/// Preserve nested repositories, then ask the enclosing worktree about the
/// fixed-name directory's files.
fn fixed_directory_keep_reason(worktree: &Path, name: &str) -> Option<String> {
    nested_repository_keep_reason(worktree, name).or_else(|| git_files_keep_reason(worktree, name))
}

fn root_bytes(worktree: &Path, root: &BuildRoot) -> u64 {
    if root.symlink {
        return 0;
    }
    tree_size_bytes(&worktree.join(&root.rel))
}

fn measured(meta: &std::fs::Metadata, path: &Path) -> u64 {
    if meta.file_type().is_symlink() {
        return 0;
    }
    tree_size_bytes(path)
}

/// Phase one over one class of worktree under `repo_root`: record why each
/// skipped worktree (and each of its artifact directories) is kept, and
/// return the artifact directories that may be removed.
pub fn collect(
    repo_root: &Path,
    class: &WorktreeClass<'_>,
    now: SystemTime,
    activity_window: Duration,
    euid: u32,
    report: &mut ReclaimReport,
) -> Vec<ArtifactDir> {
    collect_with_discovery(
        repo_root,
        class,
        now,
        activity_window,
        euid,
        report,
        &build_tree::discover_build_roots,
    )
}

fn collect_with_discovery(
    repo_root: &Path,
    class: &WorktreeClass<'_>,
    now: SystemTime,
    activity_window: Duration,
    euid: u32,
    report: &mut ReclaimReport,
    discover: &dyn Fn(&Path) -> Vec<BuildRoot>,
) -> Vec<ArtifactDir> {
    let mut candidates = Vec::new();
    for entry in super::enumerate_worktree_dirs(repo_root) {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(num) = (class.parse_name)(&name) else {
            continue;
        };
        report.scanned += 1;
        let worktree = entry.path().canonicalize().unwrap_or_else(|_| entry.path());
        let dir = |name: &str, bytes: u64| ArtifactDir {
            class: class.prefix,
            num,
            worktree: worktree.clone(),
            name: name.to_string(),
            bytes,
        };

        let skip = if class.prefix == "issue"
            && crate::tokens_pool::private_workspace::export::has_issue(repo_root, num)
        {
            Some(
                "private-workspace issue (.loom/private-jobs): its worktree is not ours to trim"
                    .into(),
            )
        } else {
            let decision = (class.classify)(&worktree, num);
            reclaim_skip_reason(&decision, &worktree, now, activity_window)
        };
        for (name, path, meta) in artifact_dirs(&worktree) {
            if let Some(reason) = &skip {
                report
                    .kept
                    .push((dir(&name, measured(&meta, &path)), reason.clone()));
                continue;
            }
            if let Err(why) = vet_path_inside(&worktree, &path) {
                report
                    .kept
                    .push((dir(&name, 0), format!("not reclaimed: {why}")));
                continue;
            }
            if !owned_by_us(meta.uid(), euid) {
                report.kept.push((
                    dir(&name, measured(&meta, &path)),
                    format!("owned by uid {}, not this daemon's", meta.uid()),
                ));
                continue;
            }
            let keep_reason = fixed_directory_keep_reason(&worktree, &name);
            let artifact = dir(&name, measured(&meta, &path));
            match keep_reason {
                Some(why) => report.kept.push((artifact, why)),
                None => candidates.push(artifact),
            }
        }
        for root in discover(&worktree) {
            match fixed_ancestor(&worktree, &root.rel) {
                Ok(Some(_)) => continue, // The fixed directory is reported as a whole.
                Ok(None) => {}
                Err(e) => {
                    report.kept.push((
                        dir(&root.rel, 0),
                        format!("cannot verify fixed directory membership: {e}"),
                    ));
                    continue;
                }
            }
            let artifact = dir(&root.rel, root_bytes(&worktree, &root));
            match skip
                .clone()
                .or_else(|| build_root_keep_reason(&worktree, &root, euid))
            {
                Some(why) => report.kept.push((artifact, why)),
                None => candidates.push(artifact),
            }
        }
        if let Some(reason) = skip {
            report.skipped.push((num, reason));
        }
    }
    candidates
}

/// A stop condition that never fires: the scheduled tier's.
#[must_use]
pub fn never_stop(_: &ArtifactDir) -> Option<String> {
    None
}

fn check_processes(
    artifact: &ArtifactDir,
    path: &Path,
    probes: &ArtifactProbes<'_>,
) -> Result<(), String> {
    let holders = (probes.executing_within)(path);
    if !holders.is_empty() {
        return Err(ProtectedArtifact {
            name: artifact.name.clone(),
            holders,
        }
        .reason());
    }
    match (probes.open_handles)(path) {
        Some(false) => Ok(()),
        Some(true) => Err("a process holds a file open under it".into()),
        None => {
            Err("open-handle probe unavailable (no /proc, no lsof): cannot verify it is free"
                .into())
        }
    }
}

/// Revalidate the candidate immediately before a real or reported removal.
/// A fixed-name directory and a discovered root are both asked the same
/// questions here as in [`collect`], since either may have changed since:
/// a repository may have appeared in either, and a discovered root may have
/// become tracked, mixed or another repository's. A root something else is
/// saved in yields only cargo's own files ([`Removal::CargoFiles`]), decided
/// here rather than in [`collect`] so a file saved since is seen.
fn check_removal(
    artifact: &ArtifactDir,
    path: &Path,
    probes: &ArtifactProbes<'_>,
) -> Result<Removal, String> {
    let fixed = fixed_artifact_names().any(|name| name == artifact.name);
    if !fixed {
        // A previously independent path may now pass through a link or
        // name part of a fixed directory. Only the parent may reclaim it.
        match fixed_ancestor(&artifact.worktree, &artifact.name) {
            Ok(Some(name)) => return Err(format!("covered by fixed directory {name}")),
            Ok(None) => {}
            Err(e) => return Err(format!("cannot verify fixed directory membership: {e}")),
        }
        vet_path_inside(&artifact.worktree, path)?;
    }
    // Pin the inode across the scan and probes so even an unlinked inode
    // cannot be recycled before we compare it with the pathname.
    let directory = fs::File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!(
            "nested Git repository check incomplete (cannot open {} as a non-symlink directory: {e})",
            artifact.name
        ))?;
    let identity_error = |e: io::Error| format!("cannot verify directory identity: {e}");
    let before = identity_and_ctime(directory.metadata().map_err(identity_error)?);
    let keep_reason = if fixed {
        fixed_directory_keep_reason(&artifact.worktree, &artifact.name)
    } else {
        build_root_directory_keep_reason(&artifact.worktree, &artifact.name, probes.euid)
    };
    if let Some(why) = keep_reason {
        return Err(why);
    }
    let removal = if fixed {
        Removal::Whole
    } else {
        let ownership = build_tree::cargo_owned(path).map_err(|why| {
            format!("cannot say which of its files are cargo's ({why}): nothing reclaimed")
        })?;
        if ownership.everything_is_cargo() {
            Removal::Whole
        } else {
            Removal::CargoFiles(ownership)
        }
    };
    check_processes(artifact, path, probes)?;
    let after = identity_and_ctime(fs::symlink_metadata(path).map_err(identity_error)?);
    if after != before {
        return Err("directory changed during the repository scan or process probes".into());
    }
    Ok(removal)
}

/// What [`check_removal`] lets go of a discovered build root.
enum Removal {
    /// The whole directory.
    Whole,
    /// Cargo's own files only: something else is saved in the root
    /// (#17652), and it stays where it is.
    CargoFiles(build_tree::Ownership),
}

/// Take cargo's files out of a root something else is saved in, then the
/// directories they alone filled. A file that is no longer the one the walk
/// read is left alone. An empty directory is cargo's only once it held one
/// of cargo's files; one a person made is never removed.
fn remove_cargo_files(path: &Path, ownership: &build_tree::Ownership) -> Result<(), String> {
    let mut first_error = None;
    for (rel, id) in ownership.cargo_files() {
        let file = path.join(rel);
        if !id.is_still(&file) {
            continue;
        }
        if let Err(e) = fs::remove_file(&file) {
            if e.kind() != io::ErrorKind::NotFound {
                first_error.get_or_insert_with(|| format!("cannot remove {}: {e}", rel.display()));
            }
        }
    }
    for rel in ownership.emptied_directories() {
        let dir = path.join(rel);
        if fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_none()) {
            let _ = fs::remove_dir(&dir);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Record a partly reclaim: the bytes of cargo's files as removed, the rest
/// as kept, with what is left so an operator can find it.
fn record_partly_reclaimed(
    report: &mut ReclaimReport,
    mut artifact: ArtifactDir,
    ownership: &build_tree::Ownership,
) {
    let total = ownership.unclaimed().count();
    let left: Vec<String> = ownership
        .unclaimed()
        .take(3)
        .map(|rel| rel.display().to_string())
        .collect();
    let kept = ArtifactDir {
        bytes: artifact.bytes.saturating_sub(ownership.cargo_bytes()),
        ..artifact.clone()
    };
    artifact.bytes = ownership.cargo_bytes();
    record_removal(report, artifact);
    report.kept.push((
        kept,
        format!(
            "holds {total} other file(s) cargo's records do not account for ({}): kept in place",
            left.join(", ")
        ),
    ));
}

/// Phase two: remove `candidates` largest first, asking `stop` before each.
///
/// `stop` is judged per volume ([`ArtifactProbes::volume`]): once it answers
/// for a candidate, that candidate and every later one on the same volume are
/// deferred with its reason, without asking again, while candidates on every
/// other volume carry on. Candidates are sorted globally across roots, so
/// without this a large cache on a healthy volume would end the pass before
/// the pressured volume was touched (#11129 review).
pub fn remove(
    mut candidates: Vec<ArtifactDir>,
    dry_run: bool,
    probes: &ArtifactProbes<'_>,
    stop: &dyn Fn(&ArtifactDir) -> Option<String>,
    report: &mut ReclaimReport,
) {
    report.dry_run = dry_run;
    candidates.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path().cmp(&b.path())));
    let mut satisfied: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
    for artifact in candidates {
        let volume = (probes.volume)(&artifact.worktree);
        if let Some(why) = volume.and_then(|v| satisfied.get(&v)) {
            report.deferred.push((artifact, why.clone()));
            continue;
        }
        if let Some(why) = stop(&artifact) {
            if let Some(v) = volume {
                satisfied.insert(v, why.clone());
            }
            report.stopped.get_or_insert_with(|| why.clone());
            report.deferred.push((artifact, why));
            continue;
        }
        let path = artifact.path();
        let removal = match check_removal(&artifact, &path, probes) {
            Err(why) => {
                report.kept.push((artifact, why));
                continue;
            }
            Ok(removal) => removal,
        };
        let partly = match &removal {
            Removal::CargoFiles(ownership) => Some(ownership),
            Removal::Whole => None,
        };
        if dry_run {
            match partly {
                Some(ownership) => record_partly_reclaimed(report, artifact, ownership),
                None => record_removal(report, artifact),
            }
            continue;
        }
        match removal {
            Removal::Whole => match std::fs::remove_dir_all(&path) {
                Ok(()) => record_removal(report, artifact),
                Err(e) => report.failed.push((artifact, e.to_string())),
            },
            Removal::CargoFiles(ref ownership) => match remove_cargo_files(&path, ownership) {
                Ok(()) => record_partly_reclaimed(report, artifact, ownership),
                Err(why) => report.failed.push((artifact, why)),
            },
        }
    }
}

fn record_removal(report: &mut ReclaimReport, artifact: ArtifactDir) {
    match report
        .reclaimed
        .iter_mut()
        .find(|(n, _)| *n == artifact.num)
    {
        Some((_, names)) => names.push(artifact.name.clone()),
        None => report
            .reclaimed
            .push((artifact.num, vec![artifact.name.clone()])),
    }
    report.removed.push(artifact);
}

/// [`collect`] then [`remove`] over one class under one root.
#[must_use]
pub fn reclaim_kept(
    repo_root: &Path,
    class: &WorktreeClass<'_>,
    dry_run: bool,
    activity_window: Duration,
    probes: &ArtifactProbes<'_>,
    stop: &dyn Fn(&ArtifactDir) -> Option<String>,
) -> ReclaimReport {
    let mut report = ReclaimReport::default();
    let candidates =
        collect(repo_root, class, SystemTime::now(), activity_window, probes.euid, &mut report);
    remove(candidates, dry_run, probes, stop, &mut report);
    report
}

/// Log the below-floor cross-root pass ([`reclaim_idle_targets_below_floor`]).
pub fn log_idle_target_report(repo_root: &Path, report: &ReclaimReport) {
    log_report(repo_root, report, "below-floor issue/pr");
}

/// Log one pass over `repo_root` (`class`: `"issue"` or `"pr"`).
pub fn log_report(repo_root: &Path, report: &ReclaimReport, class: &str) {
    let holds_bytes = report.bytes_kept() > 0;
    if report.removed.is_empty() && report.failed.is_empty() && !holds_bytes {
        log::debug!(
            "worktree_reaper: {} {class}-<N> artifact reclaim: nothing to reclaim ({})",
            repo_root.display(),
            report.detail()
        );
    } else {
        log::info!(
            "worktree_reaper: {} {class}-<N> artifact reclaim: {} reclaimed={:?}",
            repo_root.display(),
            report.detail(),
            report.reclaimed
        );
    }
    for a in &report.removed {
        log::info!(
            "worktree_reaper: category={CATEGORY} worktree={} dir={} bytes={} dry_run={}",
            a.worktree.display(),
            a.name,
            a.bytes,
            report.dry_run
        );
    }
    for (a, why) in &report.kept {
        if a.bytes > 0 {
            log::info!("worktree_reaper: keeping {} (bytes={}): {why}", a.label(), a.bytes);
        } else {
            log::debug!("worktree_reaper: keeping {} (bytes=0): {why}", a.label());
        }
    }
    for (a, why) in &report.deferred {
        log::info!("worktree_reaper: deferring {} (bytes={}): {why}", a.label(), a.bytes);
    }
    for (a, why) in &report.failed {
        log::warn!(
            "worktree_reaper: category={CATEGORY} could not remove {}: {why}",
            a.path().display()
        );
    }
    for (num, reason) in &report.skipped {
        log::debug!(
            "worktree_reaper: {} artifact reclaim skipping {class}-{num}: {reason}",
            repo_root.display()
        );
    }
}

// ============================================================================
// The below-floor eager tier, across every registered root (#11071)
// ============================================================================

/// Stop (for `artifact`'s volume only — see [`remove`]) once the volume
/// holding it has `floor_gb` free, or when its free space cannot be measured
/// (never delete for a need nobody can see).
fn floor_reached(artifact: &ArtifactDir, floor_gb: u64) -> Option<String> {
    match crate::disk_headroom::path_free_gb(&artifact.worktree) {
        Some(free) if free >= floor_gb => {
            Some(format!("free space back above the floor ({free}G >= {floor_gb}G)"))
        }
        Some(_) => None,
        None => Some("free space unmeasurable — stopping rather than guessing".to_string()),
    }
}

/// The eager tier's idle-target pass: kept-worktree artifacts across **every
/// registered root**, largest first, stopping on each volume once that
/// volume's free space is back above `floor_gb`. Each volume is judged
/// against the same floor on its own: a volume already above it keeps its
/// caches, and one below it is reclaimed whichever root's probe triggered
/// the pass.
///
/// The eager tier's own root is the dispatch loop's probe root, which on a
/// fleet host is the daemon's checkout (`~/loom-daemon`) and holds no
/// worktrees, so before #11071 nothing below the floor ever reached a repo's
/// kept worktrees. This pass does, without the forge: the classifier runs
/// with the issue and PR state unknown, which leaves exactly its local
/// in-use gates (live claim, `.loom-in-use`, a process in the worktree) plus
/// the activity window, and can never decide to remove a worktree. A root
/// whose scheduled pass is in flight is skipped (#7512).
#[must_use]
pub fn reclaim_idle_targets_below_floor(fallback_root: &Path, floor_gb: u64) -> ReclaimReport {
    let roots = crate::workspace_registry::WorkspaceRegistry::load_effective_roots(fallback_root);
    let stop = |a: &ArtifactDir| floor_reached(a, floor_gb);
    reclaim_idle_targets(&roots, false, &production_artifact_probes(), &stop)
}

/// `loom-daemon clean`'s view: every idle kept-worktree artifact directory
/// across `roots`, with no floor (so `--dry-run` lists all of them).
#[must_use]
pub fn clean_idle_targets(roots: &[PathBuf], dry_run: bool) -> ReclaimReport {
    reclaim_idle_targets(roots, dry_run, &production_artifact_probes(), &never_stop)
}

/// [`reclaim_idle_targets_below_floor`]'s body over explicit `roots`.
#[must_use]
pub fn reclaim_idle_targets(
    roots: &[PathBuf],
    dry_run: bool,
    probes: &ArtifactProbes<'_>,
    stop: &dyn Fn(&ArtifactDir) -> Option<String>,
) -> ReclaimReport {
    let window = resolve_activity_window();
    let now = SystemTime::now();
    let mut report = ReclaimReport::default();
    let mut candidates = Vec::new();
    let mut guards = Vec::new();
    for root in roots {
        let Some(guard) = super::try_enter_reclaim(root) else {
            log::debug!(
                "worktree_reaper: {} idle-target pass skipped: another reclaim pass is in flight",
                root.display()
            );
            continue;
        };
        guards.push(guard);
        let config = super::read_worktree_reaper_config(root);
        let opts = super::reaper_clean_options(super::resolve_grace_period(&config));
        let active = crate::worktree_ops::liveness::active_spawn_loop_issues(root);
        let registered = clean::registered_worktree_paths(root);
        let is_registered = clean::is_registered_worktree_probe(&registered);
        let unknown_state = |_: u32| "UNKNOWN".to_string();
        let no_close = |_: u32| None;
        let unknown_pr = |_: u32| PrStatus::Unknown;
        let unreachable = |_: u32| false;
        // An editable install only ever turns a decision into another
        // reclaimable skip, so the `pip` probe per worktree is not run here.
        let no_editables = |_: &Path| Vec::new();
        let probes_issue = clean::WorktreeProbes {
            editable_installs: &no_editables,
            ..clean::production_probes(
                &active,
                &unknown_state,
                &no_close,
                &unknown_pr,
                &unreachable,
                &is_registered,
                Utc::now(),
            )
        };
        let classify_issue =
            |p: &Path, n: u32| clean::classify_worktree(p, n, &opts, &probes_issue);
        let issue = WorktreeClass {
            prefix: "issue",
            parse_name: &crate::worktree_ops::naming::issue_from_worktree,
            classify: &classify_issue,
        };
        candidates.extend(collect(root, &issue, now, window, probes.euid, &mut report));

        let unreachable_pr = |_: &Path| false;
        let probes_pr = clean::PrWorktreeProbes {
            editable_installs: &no_editables,
            ..clean::production_pr_probes(&unknown_pr, &unreachable_pr, Utc::now())
        };
        let classify_pr = |p: &Path, n: u32| clean::classify_pr_worktree(p, n, &opts, &probes_pr);
        let pr = WorktreeClass {
            prefix: "pr",
            parse_name: &crate::worktree_ops::naming::pr_from_worktree,
            classify: &classify_pr,
        };
        candidates.extend(collect(root, &pr, now, window, probes.euid, &mut report));
    }
    remove(candidates, dry_run, probes, stop, &mut report);
    drop(guards);
    report
}

#[cfg(test)]
#[path = "artifact_reclaim_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "build_root_tests.rs"]
mod build_root_tests;
