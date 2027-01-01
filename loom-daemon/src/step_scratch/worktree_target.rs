//! Step-exit stripping of regenerable Cargo profile folders inside
//! `<worktree>/target` (`target/{debug,release}/{.fingerprint,build,deps,incremental}`).
//!
//! When an agent explicitly builds into `<worktree>/target` instead of Loom's
//! per-run target directory, multi-GiB `.rlib`/`.rmeta`/incremental outputs can
//! otherwise sit on disk until a periodic reaper pass visits the worktree (or
//! indefinitely when the worktree stays preserved). At step exit, once the
//! step's process tree has drained, stripping only Cargo's generated profile
//! subdirectories frees 90%+ of the build footprint while leaving uplifted
//! top-level binaries (`target/{debug,release}/<bin>`), user files outside
//! those generated folders, symlinks, and any tracked or non-ignored files
//! untouched.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::generated_artifact::build_tree;
use crate::proc_exec::{run_bounded, Completion};
use crate::step_role::StepRole;
use crate::target_orphan_reclaim::{
    current_euid, owned_by_us, production_open_handles, vet_path_inside,
};
use crate::worktree_ops::safety::find_processes_executing_within;

/// Cargo's two-line `CACHEDIR.TAG` header.
const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
                         # This file is a cache directory tag created by cargo.\n";

const MARKER_READ_LIMIT: u64 = 4096;
const PROFILES: [&str; 2] = ["debug", "release"];
/// `.fingerprint` goes first so an interrupted strip still forces Cargo to
/// rebuild cleanly on a subsequent invocation.
const GENERATED: [&str; 4] = [".fingerprint", "build", "deps", "incremental"];
const GIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Process and ownership probes, injectable for unit tests.
pub struct StripProbes<'a> {
    pub euid: u32,
    /// `Some(true)` when a live process holds or executes within the path,
    /// `Some(false)` when proven free, `None` when the check could not run.
    pub in_use: &'a dyn Fn(&Path) -> Option<bool>,
}

impl StripProbes<'static> {
    /// Production probes on a host-native workspace (open file handles plus
    /// live executable images under `target/`).
    #[must_use]
    pub fn host_production() -> Self {
        Self {
            euid: current_euid(),
            in_use: &host_target_in_use,
        }
    }

    /// Production probes inside a Linux seat container namespace.
    #[must_use]
    pub fn seat_production() -> Self {
        #[cfg(target_os = "linux")]
        let in_use: &'static dyn Fn(&Path) -> Option<bool> =
            &crate::scratch_root_reaper::directory_in_use_in_namespace;
        #[cfg(not(target_os = "linux"))]
        let in_use: &'static dyn Fn(&Path) -> Option<bool> = &host_target_in_use;
        Self {
            euid: current_euid(),
            in_use,
        }
    }
}

fn host_target_in_use(target: &Path) -> Option<bool> {
    if !find_processes_executing_within(target).is_empty() {
        return Some(true);
    }
    production_open_handles(target)
}

/// Vetted folders and freed-byte count ready to unlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripPlan {
    pub worktree: PathBuf,
    pub folders: Vec<PathBuf>,
    pub bytes: u64,
}

/// Result of [`strip_worktree_target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StripOutcome {
    /// No `target/` directory or none of the generated profile folders exist.
    Absent,
    /// Left untouched because a safety gate refused.
    Kept(String),
    /// All vetted generated folders were removed.
    Stripped { bytes: u64, folders: usize },
    /// Removal failed part-way through.
    Failed { freed_bytes: u64, error: String },
}

fn own_real_dir(path: &Path, euid: u32) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Ok(false);
            }
            if !owned_by_us(meta.uid(), euid) {
                return Err(format!("owned by uid {}, not {}", meta.uid(), euid));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

fn read_small_regular(path: &Path, limit: u64) -> Option<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn has_cargo_marker(target: &Path, euid: u32) -> bool {
    let tag_ok = read_small_regular(&target.join("CACHEDIR.TAG"), MARKER_READ_LIMIT)
        .is_some_and(|text| text.starts_with(CARGO_TAG));
    if tag_ok {
        return true;
    }
    std::fs::symlink_metadata(target.join(".rustc_info.json"))
        .is_ok_and(|meta| meta.is_file() && owned_by_us(meta.uid(), euid))
}

/// Candidate `target/{debug,release}/{.fingerprint,build,deps,incremental}`
/// directories that currently exist as real directories owned by `euid`. Any
/// symlink at `target`, `<profile>`, or `<generated>` aborts with `Err`.
pub fn candidate_generated_folders(target: &Path, euid: u32) -> Result<Vec<PathBuf>, String> {
    let mut folders = Vec::new();
    for profile in PROFILES {
        let profile_dir = target.join(profile);
        match std::fs::symlink_metadata(&profile_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!("target/{profile} is not a real directory"));
                }
                if !owned_by_us(meta.uid(), euid) {
                    return Err(format!("target/{profile} owned by uid {}", meta.uid()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot stat target/{profile}: {e}")),
        }
        for name in GENERATED {
            let folder = profile_dir.join(name);
            match std::fs::symlink_metadata(&folder) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(format!("target/{profile}/{name} is not a real directory"));
                    }
                    if !owned_by_us(meta.uid(), euid) {
                        return Err(format!("target/{profile}/{name} owned by uid {}", meta.uid()));
                    }
                    folders.push(folder);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot stat target/{profile}/{name}: {e}")),
            }
        }
    }
    Ok(folders)
}

fn run_git(worktree: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.arg("-C")
        .arg(worktree)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "--literal-pathspecs",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    match run_bounded(cmd, GIT_TIMEOUT) {
        Ok(Completion::Exited(out)) if out.status.success() && out.stderr.is_empty() => {
            Ok(out.stdout)
        }
        Ok(Completion::Exited(out)) if out.status.success() => {
            Err(format!("git {} emitted stderr diagnostic", args[0]))
        }
        _ => Err(format!("git {} failed", args[0])),
    }
}

/// Verify `worktree` is a Git checkout where nothing under `target/` is
/// tracked in the index or `HEAD`, and no non-ignored untracked files exist
/// inside the generated profile subdirectories.
fn verify_git_untracked_and_ignored(worktree: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(worktree.join(".git")).is_err() {
        return Err("not a Git checkout (missing .git)".into());
    }
    let mut top = run_git(worktree, &["rev-parse", "--show-toplevel"])?;
    if top.last() == Some(&b'\n') {
        top.pop();
    }
    let canonical_wt = worktree
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize worktree: {e}"))?;
    let top_path = Path::new(std::str::from_utf8(&top).map_err(|_| "non-UTF-8 git toplevel")?)
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize git toplevel: {e}"))?;
    if top_path != canonical_wt {
        return Err("Git resolves the worktree to a different toplevel".into());
    }
    if !run_git(worktree, &["ls-files", "--stage", "-z", "--", "target"])?.is_empty() {
        return Err("Git tracks files under target/".into());
    }
    // Check HEAD when the branch is not unborn.
    if run_git(worktree, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).is_ok()
        && !run_git(worktree, &["ls-tree", "-z", "HEAD", "--", "target"])?.is_empty()
    {
        return Err("HEAD commits files under target/".into());
    }
    let mut ls_args = vec![
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
    ];
    let rel_paths: Vec<String> = PROFILES
        .iter()
        .flat_map(|p| GENERATED.iter().map(move |g| format!("target/{p}/{g}")))
        .collect();
    for p in &rel_paths {
        ls_args.push(p.as_str());
    }
    if !run_git(worktree, &ls_args)?.is_empty() {
        return Err("generated folders contain tracked or non-ignored untracked files".into());
    }
    Ok(())
}

/// Hard-link-aware measurement of bytes actually freed when `folders` are
/// unlinked (an uplifted binary hard-linked outside `deps/` retains its link).
fn freed_bytes_across(folders: &[PathBuf]) -> std::io::Result<u64> {
    let mut bytes = 0u64;
    let mut links: HashMap<(u64, u64), u64> = HashMap::new();
    let mut stack: Vec<PathBuf> = folders.to_vec();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
                continue;
            }
            let seen = links.entry((meta.dev(), meta.ino())).or_insert(0);
            *seen += 1;
            if *seen == meta.nlink() {
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    Ok(bytes)
}

/// Vet `<worktree>/target` and measure the bytes its generated profile folders
/// will free. Returns `Ok(None)` when there is nothing to strip (`Absent`),
/// `Ok(Some(plan))` when every safety gate passed, or `Err(why)` when a gate
/// kept the tree.
pub fn plan_strip(worktree: &Path, probes: &StripProbes<'_>) -> Result<Option<StripPlan>, String> {
    if !own_real_dir(worktree, probes.euid)? {
        return Ok(None);
    }
    let target = worktree.join("target");
    match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("target is not a real directory".into());
            }
            if !owned_by_us(meta.uid(), probes.euid) {
                return Err(format!("target owned by uid {}, not {}", meta.uid(), probes.euid));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot stat target: {e}")),
    }
    let folders = candidate_generated_folders(&target, probes.euid)?;
    if folders.is_empty() {
        return Ok(None);
    }
    if !has_cargo_marker(&target, probes.euid) {
        return Err("no Cargo CACHEDIR.TAG or .rustc_info.json in target/".into());
    }
    verify_git_untracked_and_ignored(worktree)?;
    match build_tree::nested_repository(worktree, "target") {
        Ok(None) => {}
        Ok(Some(found)) => return Err(format!("holds a nested Git repository at {found}")),
        Err(why) => return Err(format!("nested Git repository check incomplete: {why}")),
    }
    match (probes.in_use)(&target) {
        Some(false) => {}
        Some(true) => return Err("a live process holds or executes files under target/".into()),
        None => return Err("open-handle probe unavailable".into()),
    }
    let bytes = freed_bytes_across(&folders)
        .map_err(|e| format!("cannot measure generated folders: {e}"))?;
    Ok(Some(StripPlan {
        worktree: worktree.to_path_buf(),
        folders,
        bytes,
    }))
}

/// Unlink the vetted folders of `plan`, re-verifying each is still a real
/// directory immediately before `remove_dir_all`.
pub fn execute_plan(plan: &StripPlan, euid: u32) -> StripOutcome {
    let mut removed = 0usize;
    let mut freed = 0u64;
    for folder in &plan.folders {
        match own_real_dir(folder, euid) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(why) => {
                return StripOutcome::Failed {
                    freed_bytes: freed,
                    error: why,
                };
            }
        }
        let folder_bytes = freed_bytes_across(std::slice::from_ref(folder)).unwrap_or(0);
        if let Err(e) = std::fs::remove_dir_all(folder) {
            return StripOutcome::Failed {
                freed_bytes: freed,
                error: format!("{}: {e}", folder.display()),
            };
        }
        removed += 1;
        freed = freed.saturating_add(folder_bytes);
    }
    if removed == 0 {
        StripOutcome::Absent
    } else {
        // Use the pre-computed joint hard-link byte total when every planned
        // folder went cleanly, so cross-folder hard links are counted accurately.
        let bytes = if removed == plan.folders.len() {
            plan.bytes
        } else {
            freed
        };
        StripOutcome::Stripped {
            bytes,
            folders: removed,
        }
    }
}

/// Vet and strip Cargo's generated profile folders in `<worktree>/target`.
#[must_use]
pub fn strip_worktree_target(worktree: &Path, probes: &StripProbes<'_>) -> StripOutcome {
    match plan_strip(worktree, probes) {
        Ok(None) => StripOutcome::Absent,
        Ok(Some(plan)) => execute_plan(&plan, probes.euid),
        Err(why) => StripOutcome::Kept(why),
    }
}

/// Strip regenerable Cargo profile folders across every real worktree directory
/// under `<clone_root>/.loom/worktrees/` (used at seat step exit, while the
/// seat's exclusive lease excludes any sibling step).
#[must_use]
pub fn strip_clone_worktrees(
    clone_root: &Path,
    probes: &StripProbes<'_>,
) -> Vec<(PathBuf, StripOutcome)> {
    let wt_root = clone_root.join(".loom/worktrees");
    if vet_path_inside(clone_root, &wt_root).is_err() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&wt_root) else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let outcome = strip_worktree_target(&path, probes);
        if outcome != StripOutcome::Absent {
            results.push((path, outcome));
        }
    }
    results
}

/// Extract the numeric issue/PR item from a sweep id or role-runner label.
#[must_use]
pub fn item_from_sweep_label(label: &str) -> Option<u32> {
    if let Some((_, item)) = StepRole::parse_sweep_id(label) {
        return Some(item);
    }
    for prefix in ["sweep-issue-", "sweep-pr-", "issue-", "pr-"] {
        if let Some(rest) = label.strip_prefix(prefix) {
            let digits = rest.split('-').next()?;
            if let Ok(item) = digits.parse::<u32>() {
                return Some(item);
            }
        }
    }
    label.parse::<u32>().ok()
}

/// Candidate worktrees under `<repo_root>/.loom/worktrees/` owned by the ended
/// host-native sweep `label` (`issue-<N>` / `pr-<N>`) that currently hold at
/// least one Cargo generated profile folder in `target/`.
#[must_use]
pub fn candidate_worktrees_for_sweep(repo_root: &Path, label: &str) -> Vec<PathBuf> {
    let Some(item) = item_from_sweep_label(label) else {
        return Vec::new();
    };
    let wt_root = repo_root.join(".loom/worktrees");
    if vet_path_inside(repo_root, &wt_root).is_err() {
        return Vec::new();
    }
    let euid = current_euid();
    let mut out = Vec::new();
    for prefix in ["issue", "pr"] {
        let wt = wt_root.join(format!("{prefix}-{item}"));
        if !std::fs::symlink_metadata(&wt).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let target = wt.join("target");
        if std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir())
            && candidate_generated_folders(&target, euid).is_ok_and(|f| !f.is_empty())
        {
            out.push(wt);
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn init_git_worktree(dir: &Path, gitignore: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.join(".gitignore"), gitignore).unwrap();
        run(&["add", ".gitignore"]);
        run(&["commit", "-q", "-m", "init"]);
    }

    fn write_cargo_target(wt: &Path, with_tag: bool, with_rustc_info: bool) -> PathBuf {
        let target = wt.join("target");
        std::fs::create_dir_all(&target).unwrap();
        if with_tag {
            std::fs::write(target.join("CACHEDIR.TAG"), format!("{CARGO_TAG}# extra comment\n"))
                .unwrap();
        }
        if with_rustc_info {
            std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        }
        for profile in ["debug", "release"] {
            for gen in GENERATED {
                let d = target.join(profile).join(gen);
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("artifact.rlib"), vec![0u8; 1024]).unwrap();
            }
        }
        // Uplifted binary and user note outside the 4 generated folders.
        std::fs::write(target.join("debug/loom-daemon"), vec![1u8; 512]).unwrap();
        std::fs::write(target.join("notes.txt"), "keep me").unwrap();
        target
    }

    fn free_probes() -> StripProbes<'static> {
        StripProbes {
            euid: current_euid(),
            in_use: &|_| Some(false),
        }
    }

    #[test]
    fn strips_generated_folders_with_cachedir_tag_or_rustc_info_preserving_other_files() {
        for (tag, info) in [(true, false), (false, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let wt = tmp.path().join("wt");
            init_git_worktree(&wt, "/target/\n");
            let target = write_cargo_target(&wt, tag, info);

            let outcome = strip_worktree_target(&wt, &free_probes());
            assert_eq!(
                outcome,
                StripOutcome::Stripped {
                    bytes: 8 * 1024,
                    folders: 8,
                }
            );
            for profile in ["debug", "release"] {
                for gen in GENERATED {
                    assert!(!target.join(profile).join(gen).exists());
                }
            }
            // Uplifted binary, notes, and markers remain untouched.
            assert!(target.join("debug/loom-daemon").is_file());
            assert_eq!(std::fs::read_to_string(target.join("notes.txt")).unwrap(), "keep me");
            // Idempotent second pass is Absent.
            assert_eq!(strip_worktree_target(&wt, &free_probes()), StripOutcome::Absent);
        }
    }

    #[test]
    fn refuses_without_cargo_marker_or_when_process_holds_target() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_git_worktree(&wt, "/target/\n");
        let target = write_cargo_target(&wt, false, false);

        assert!(matches!(
            strip_worktree_target(&wt, &free_probes()),
            StripOutcome::Kept(why) if why.contains("CACHEDIR.TAG")
        ));
        assert!(target.join("debug/deps/artifact.rlib").exists());

        std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        let busy = StripProbes {
            euid: current_euid(),
            in_use: &|_| Some(true),
        };
        assert!(matches!(
            strip_worktree_target(&wt, &busy),
            StripOutcome::Kept(why) if why.contains("live process")
        ));
        let unknown = StripProbes {
            euid: current_euid(),
            in_use: &|_| None,
        };
        assert!(matches!(
            strip_worktree_target(&wt, &unknown),
            StripOutcome::Kept(why) if why.contains("unavailable")
        ));
        assert!(target.join("debug/deps/artifact.rlib").exists());
    }

    #[test]
    fn refuses_symlinks_tracked_files_unignored_files_and_nested_git_repos() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Non-ignored untracked file inside generated folder (missing target/ in .gitignore).
        let unignored = tmp.path().join("unignored");
        init_git_worktree(&unignored, "");
        write_cargo_target(&unignored, true, false);
        assert!(matches!(
            strip_worktree_target(&unignored, &free_probes()),
            StripOutcome::Kept(why) if why.contains("non-ignored")
        ));
        assert!(unignored.join("target/debug/deps/artifact.rlib").exists());

        // 2. Force-tracked file under target/.
        let tracked = tmp.path().join("tracked");
        init_git_worktree(&tracked, "/target/\n");
        write_cargo_target(&tracked, true, false);
        std::fs::write(tracked.join("target/tracked.txt"), "tracked").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&tracked)
            .args(["add", "-f", "target/tracked.txt"])
            .status()
            .unwrap()
            .success());
        assert!(matches!(
            strip_worktree_target(&tracked, &free_probes()),
            StripOutcome::Kept(why) if why.contains("tracks files")
        ));

        // 3. Nested git repository inside target/.
        let nested = tmp.path().join("nested");
        init_git_worktree(&nested, "/target/\n");
        write_cargo_target(&nested, true, false);
        let sub = nested.join("target/debug/build/fixture-repo");
        init_git_worktree(&sub, "");
        assert!(matches!(
            strip_worktree_target(&nested, &free_probes()),
            StripOutcome::Kept(why) if why.contains("nested Git repository")
        ));
        assert!(sub.join(".git").exists());

        // 4. Symlinked generated folder is never followed.
        let linked = tmp.path().join("linked");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious"), "keep").unwrap();
        init_git_worktree(&linked, "/target/\n");
        let target = write_cargo_target(&linked, true, false);
        std::fs::remove_dir_all(target.join("debug/deps")).unwrap();
        std::os::unix::fs::symlink(&outside, target.join("debug/deps")).unwrap();
        assert!(matches!(
            strip_worktree_target(&linked, &free_probes()),
            StripOutcome::Kept(why) if why.contains("not a real directory")
        ));
        assert!(outside.join("precious").exists());
    }

    #[test]
    fn strip_clone_worktrees_and_sweep_label_matching_find_expected_worktrees() {
        assert_eq!(item_from_sweep_label("step-builder-42-1700000000"), Some(42));
        assert_eq!(item_from_sweep_label("step-judge-99-1700000000-r1"), Some(99));
        assert_eq!(item_from_sweep_label("sweep-issue-15-1700000000"), Some(15));
        assert_eq!(item_from_sweep_label("sweep-pr-77-1700000000"), Some(77));
        assert_eq!(item_from_sweep_label("issue-8"), Some(8));
        assert_eq!(item_from_sweep_label("not-an-item"), None);

        let tmp = tempfile::tempdir().unwrap();
        let clone = tmp.path().join("repo");
        std::fs::create_dir_all(clone.join(".loom/worktrees")).unwrap();
        let wt1 = clone.join(".loom/worktrees/issue-42");
        let wt2 = clone.join(".loom/worktrees/pr-99");
        init_git_worktree(&wt1, "/target/\n");
        init_git_worktree(&wt2, "/target/\n");
        write_cargo_target(&wt1, true, false);
        write_cargo_target(&wt2, false, true);

        assert_eq!(candidate_worktrees_for_sweep(&clone, "step-builder-42-1"), vec![wt1.clone()]);

        let results = strip_clone_worktrees(&clone, &free_probes());
        assert_eq!(results.len(), 2);
        for (_, outcome) in results {
            assert!(matches!(
                outcome,
                StripOutcome::Stripped {
                    bytes: 8192,
                    folders: 8
                }
            ));
        }
        assert!(candidate_worktrees_for_sweep(&clone, "step-builder-42-1").is_empty());
    }
}
