//! Ownership boundary for the managed-directory clean sweep (issue #5971).
//!
//! On reinstall, `sync_managed_dir` cleans each managed `.loom/` directory
//! before re-copying from `defaults/`. That sweep used to delete **every**
//! destination-only file it found, with no ownership check — so a repo-owned
//! file living inside a Loom-managed directory was silently destroyed. The
//! reported incident: a consumer repo's own `.loom/hooks/post-worktree.sh`
//! (a documented extension point Loom itself invokes from `worktree.sh`)
//! disappeared on an `install.sh --quick --yes --confirm-reinstall` upgrade,
//! so the hook simply stopped firing.
//!
//! This module answers one question for a single destination path: **is Loom
//! entitled to delete it?** Three signals, checked in this order by
//! [`OwnershipBoundary::classify`]:
//!
//! 1. **Loom ships it right now** (the caller passes `shipped_now`, derived
//!    from the corresponding `defaults/` source tree). Removable — the sweep
//!    deletes it and the copy step immediately re-writes it, so the net
//!    effect on disk is unchanged from before this module existed.
//! 2. **The repo declared it repo-owned** by listing its `.loom/`-relative
//!    path in `.loom/resync-ignore`. Never removable. This reuses the
//!    existing, already-documented pin convention that
//!    `resync-installed.sh` honors ("never overwrite this file"), extended
//!    to also mean "never delete this file".
//! 3. **A previous install recorded it** in `.loom/install-metadata.json`'s
//!    `installed_files`. Removable — Loom wrote it, so Loom may retire it.
//!
//! A pin on a path the current `defaults/` tree ships never reaches signal 2:
//! signal 1 answers first, the sweep removes the file and the copy step
//! writes the shipped bytes back over the pinned edit. The pin still holds
//! against `resync-installed.sh` between installs, so that loss is easy to
//! miss — [`OwnershipBoundary::discarded_pin_edit`] names it (issue #16917).
//!
//! Anything else has **no ownership evidence at all** and is preserved
//! (and reported), because the failure modes are not symmetric: a
//! wrongly-kept stale Loom file is cosmetic drift that the manifest-driven
//! sweeps in `scripts/install-loom.sh` / `scripts/uninstall-loom.sh` still
//! clean up, whereas a wrongly-deleted repo file is unrecoverable data loss.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// The managed directories that double as consumer extension points, so the
/// repo-owned files inside them get a consumer-owned home (issue #16396).
///
/// `.loom/hooks/` holds the `post-worktree.sh` extension point `worktree.sh`
/// runs and a customized copy of `guard-readonly-dirs.sh.template`; `.loom/roles/`
/// holds custom roles. Both are directories a linked install (epic #16387)
/// replaces with a symlink into a read-only tree, which cannot hold them.
pub(crate) const PROJECT_OWNED_DIRS: &[&str] = &["hooks", "roles"];

/// The consumer-owned home for `dir`: `<workspace>/.loom-project/<dir>/`.
pub(crate) fn project_owned_dir(workspace: &Path, dir: &str) -> PathBuf {
    workspace.join(".loom-project").join(dir)
}

/// What [`migrate_repo_owned_to_project`] did with one repo-owned file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Migrated {
    /// The consumer-owned location held no copy, so the file was moved there.
    Moved,
    /// The consumer-owned location already held the same bytes; the legacy
    /// copy was dropped so one file, not two, answers the resolvers.
    Deduplicated,
    /// The consumer-owned location holds DIFFERENT bytes. Both were kept and
    /// nothing was overwritten: which one is right is the repo's call.
    Conflict,
    /// Left where it is, because the repo pinned that exact path in
    /// `.loom/resync-ignore`. A pin is a per-path contract — "never overwrite
    /// or delete THIS path" — and whatever wires the file by that name would
    /// break if it moved; moving it is the repo's decision, not the install's.
    KeptPinned,
    /// Left where it is, because a `.claude/settings*.json` hook command still
    /// names that path (the readonly-dirs template wires its copy that way).
    /// Moving the file would leave a command pointing at nothing — a guard
    /// that silently stops firing, the #5971 failure in a new costume.
    KeptReferenced,
    /// A Claude slash command is a symlink to this legacy prompt.
    KeptRegistered,
    /// A Markdown link needs the role file at its current path.
    KeptMarkdown(String),
    /// This untracked file is local to the checkout.
    KeptIgnoredSource,
    /// Git would omit the replacement for a tracked source.
    KeptIgnoredDestination,
    /// Moving it would split a layout that resolves relative to the legacy
    /// directory (for example, a retained hook helper or a role alias).
    KeptLayout,
}

/// One migrated file: the repo-relative `from` and `to` paths and the outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Migration {
    pub from: String,
    pub to: String,
    pub outcome: Migrated,
}

/// Move the repo-owned files out of [`PROJECT_OWNED_DIRS`] into
/// `.loom-project/<dir>/` (issue #16396), returning what was done.
///
/// A file is repo-owned here exactly when the clean sweep would PRESERVE it:
/// the current `defaults/` tree does not ship it, and the previous install's
/// `installed_files` does not attribute it to Loom. A shipped path is Loom's
/// and stays; a manifest-listed path is Loom's to retire. Of the repo-owned
/// files, existing registrations are preserved: a PINNED path
/// ([`Migrated::KeptPinned`]), a path named in Claude settings
/// ([`Migrated::KeptReferenced`]), or a slash command's target
/// ([`Migrated::KeptRegistered`]) stays where its caller expects it. Only top-level regular
/// files are considered; subdirectories and symlinks are left alone.
///
/// Idempotent, and never overwrites: with no copy at the target the file is
/// moved; with an identical copy the legacy file is dropped; with a differing
/// copy both stay. A managed directory that is itself a symlink is skipped
/// whole, because a linked directory is read-only and holds no repo files.
pub(crate) fn migrate_repo_owned_to_project(
    workspace: &Path,
    defaults: &Path,
    ownership: &OwnershipBoundary,
) -> Result<Vec<Migration>, String> {
    let mut out = Vec::new();
    let Ok(inventory) = fs::read_to_string(defaults.join(".loom-hook-role-files")) else {
        return Ok(out);
    };
    let command_targets = std::cell::LazyCell::new(|| command_targets(workspace));
    let markdown_links = std::cell::LazyCell::new(|| role_markdown_links(workspace));
    let symlink_targets = std::cell::LazyCell::new(|| repo_symlink_targets(workspace));
    for &dir in PROJECT_OWNED_DIRS {
        // An incomplete defaults tree cannot establish that an absent file is repo-owned.
        let prefix = format!("{dir}/");
        let shipped: Vec<_> = inventory
            .lines()
            .filter_map(|path| path.strip_prefix(&prefix))
            .collect();
        if shipped.is_empty()
            || !shipped.iter().all(|name| {
                let path = defaults.join(dir).join(name);
                path.is_file() && fs::File::open(path).is_ok()
            })
        {
            continue;
        }
        let legacy_dir = workspace.join(".loom").join(dir);
        let Ok(meta) = fs::symlink_metadata(&legacy_dir) else {
            continue;
        };
        if !meta.is_dir()
            || workspace.join(".loom-project").is_symlink()
            || project_owned_dir(workspace, dir).is_symlink()
        {
            continue;
        }
        let mut files = Vec::new();
        let mut keep_layout = false;
        let mut alias_targets = HashSet::new();
        for entry in fs::read_dir(&legacy_dir)
            .map_err(|e| format!("Failed to read {}: {e}", legacy_dir.display()))?
        {
            let entry =
                entry.map_err(|e| format!("Failed to read {}: {e}", legacy_dir.display()))?;
            let file_type = entry
                .file_type()
                .map_err(|e| format!("Failed to inspect {}: {e}", entry.path().display()))?;
            let name = entry.file_name();
            if file_type.is_symlink() {
                alias_targets.extend(entry.path().canonicalize().ok());
                if dir == "hooks" && !defaults.join(dir).join(&name).exists() {
                    keep_layout = true;
                }
            } else if file_type.is_dir() && !defaults.join(dir).join(&name).is_dir() {
                keep_layout = true;
            } else if file_type.is_file()
                // Moving Git's directory-local rules would invalidate the ignore checks below.
                && name != ".gitignore"
                && !super::is_transient_artifact(&name.to_string_lossy())
            {
                files.push(name.to_string_lossy().into_owned());
            }
        }
        files.sort();

        // Plan the whole directory first. A hook can source any sibling by a
        // computed name, including one sorted after it or retained by a pin.
        let mut plan = Vec::new();
        for name in files {
            if defaults.join(dir).join(&name).is_file() {
                continue;
            }
            let from_rel = format!(".loom/{dir}/{name}");
            let from = legacy_dir.join(&name);
            let to = project_owned_dir(workspace, dir).join(&name);
            let to_rel = format!(".loom-project/{dir}/{name}");
            let outcome = match ownership.classify(&from_rel, false) {
                Ownership::Loom => {
                    if dir == "hooks" {
                        keep_layout = true;
                    }
                    continue;
                }
                Ownership::DeclaredRepoOwned => Migrated::KeptPinned,
                Ownership::Unknown if named_in_claude_settings(workspace, &from_rel) => {
                    Migrated::KeptReferenced
                }
                Ownership::Unknown
                    if dir == "roles"
                        && name.ends_with(".md")
                        && from
                            .canonicalize()
                            .is_ok_and(|path| command_targets.contains(&path)) =>
                {
                    Migrated::KeptRegistered
                }
                Ownership::Unknown
                    if from
                        .canonicalize()
                        .is_ok_and(|path| alias_targets.contains(&path)) =>
                {
                    Migrated::KeptLayout
                }
                Ownership::Unknown
                    if from.canonicalize().is_ok_and(|path| {
                        // The destination's own link is a conflict, reported below.
                        symlink_targets
                            .iter()
                            .any(|(link, target)| *target == path && *link != to)
                    }) =>
                {
                    // A repository symlink (a skill entry, a hooks path, ...)
                    // resolves to this file by its current location.
                    Migrated::KeptRegistered
                }
                Ownership::Unknown
                    if dir == "hooks" && hook_needs_managed_layout(&from, &shipped) =>
                {
                    Migrated::KeptLayout
                }
                Ownership::Unknown => match git_ignore_hold(workspace, &from_rel, &to_rel)? {
                    Some(hold) => hold,
                    None => destination_outcome(&from, &to)
                        .map_err(|e| format!("Failed to inspect {to_rel}: {e}"))?,
                },
            };
            let outcome = if matches!(outcome, Migrated::Moved | Migrated::Deduplicated) {
                match &*markdown_links {
                    Ok(links) => links
                        .get(Path::new(&from_rel))
                        .map_or(outcome, |locations| Migrated::KeptMarkdown(locations.join(", "))),
                    Err(reason) => Migrated::KeptMarkdown(reason.clone()),
                }
            } else {
                outcome
            };
            if dir == "hooks" && !matches!(outcome, Migrated::Moved | Migrated::Deduplicated) {
                keep_layout = true;
            }
            plan.push(Migration {
                from: from_rel,
                to: to_rel,
                outcome,
            });
        }

        for mut entry in plan {
            let from = workspace.join(&entry.from);
            let to = workspace.join(&entry.to);
            match entry.outcome {
                Migrated::Moved | Migrated::Deduplicated if keep_layout => {
                    entry.outcome = Migrated::KeptLayout;
                }
                Migrated::Moved => {
                    fs::create_dir_all(project_owned_dir(workspace, dir))
                        .map_err(|e| format!("Failed to create .loom-project/{dir}: {e}"))?;
                    relocate(&from, &to).map_err(|e| {
                        format!("Failed to move {} to {}: {e}", entry.from, entry.to)
                    })?;
                }
                Migrated::Deduplicated => {
                    // Recheck at removal time in case the destination changed since planning.
                    if !matches!(destination_outcome(&from, &to), Ok(Migrated::Deduplicated)) {
                        return Err(format!("Destination changed during migration: {}", entry.to));
                    }
                    fs::remove_file(&from)
                        .map_err(|e| format!("Failed to remove duplicate {}: {e}", entry.from))?;
                }
                _ => {}
            }
            out.push(entry);
        }
    }
    Ok(out)
}

/// A consumer hook can import the managed library or call a shipped sibling.
fn hook_needs_managed_layout(path: &Path, shipped: &[&str]) -> bool {
    fs::read(path).map_or(true, |bytes| {
        let text = String::from_utf8_lossy(&bytes);
        text.contains("../")
            || text.contains("scripts/lib/")
            || text.lines().any(|line| {
                !line.trim_ascii_start().starts_with('#')
                    && shipped.iter().any(|name| line.contains(name))
            })
    })
}

/// Index the Markdown links that would lose their source directory or target.
/// Read the working files (including untracked documentation) before any role
/// moves. Git's NUL separators keep punctuation in a filename unambiguous.
fn role_markdown_links(workspace: &Path) -> Result<HashMap<PathBuf, Vec<String>>, String> {
    let mut args = vec![
        "grep",
        "--no-color",
        "--no-column",
        "--no-heading",
        "--no-break",
        "--full-name",
        "-z",
        "-InoE",
    ];
    if crate::git_utils::is_git_repo(workspace) {
        args.push("--untracked");
    } else {
        args.extend(["--no-index", "--exclude-standard"]);
    }
    // Inline links/images and reference definitions, including angle-bracket destinations.
    const LINK: &str = r"(\]\(|^[[:space:]]*\[[^]]+\]:)[[:space:]]*(<[^>]+>|([^()[:space:]]|\([^()[:space:]]*\))+)";
    args.extend(["-e", LINK, "--", ":(icase)*.md", ":(icase)*.markdown"]);
    let output = crate::git_utils::git_run(workspace, &args).map_err(|e| e.to_string())?;
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err("could not inspect Markdown links".into());
    }
    let records = String::from_utf8(output.stdout).map_err(|e| e.to_string())?;
    let mut records = records.as_str();
    let canonical_workspace = workspace.canonicalize().map_err(|e| e.to_string())?;
    let legacy = Path::new(".loom/roles");
    let project = project_owned_dir(workspace, "roles");
    let mut links: HashMap<PathBuf, Vec<String>> = HashMap::new();
    while !records.is_empty() {
        let (doc, rest) = records.split_once('\0').ok_or("missing Markdown path")?;
        let (line, rest) = rest
            .split_once('\0')
            .ok_or("missing Markdown line number")?;
        let (matched, rest) = rest
            .split_once('\n')
            .ok_or("missing Markdown destination")?;
        records = rest;
        let Some(target) = matched
            .strip_prefix("](")
            .or_else(|| matched.split_once("]:").map(|(_, v)| v))
        else {
            continue;
        };
        let target = target.trim().trim_start_matches('<').trim_end_matches('>');
        let target = target.split(['#', '?']).next().unwrap_or_default();
        if target.is_empty()
            || target.starts_with("//")
            || target.contains("://")
            || target.starts_with("mailto:")
        {
            continue;
        }
        let source = workspace.join(doc);
        let Some(parent) = source.parent() else {
            continue;
        };
        let destination = match target.strip_prefix('/') {
            Some(repo_relative) => workspace.join(repo_relative),
            None => parent.join(target),
        };
        let Ok(resolved) = destination.canonicalize() else {
            continue;
        };
        let location = format!("{doc}:{line} -> {target}");
        let doc = Path::new(doc);
        let in_role = doc.parent() == Some(legacy);
        if let Some(rel) = resolved
            .strip_prefix(&canonical_workspace)
            .ok()
            .filter(|p| p.parent() == Some(legacy) || p.parent() == Some(Path::new(".loom/hooks")))
        {
            links
                .entry(rel.to_owned())
                .or_default()
                .push(location.clone());
        }
        if in_role
            && !target.starts_with('/')
            && project.join(target).canonicalize().ok().as_ref() != Some(&resolved)
        {
            links.entry(doc.to_owned()).or_default().push(location);
        }
    }
    Ok(links)
}

fn destination_outcome(from: &Path, to: &Path) -> std::io::Result<Migrated> {
    match fs::symlink_metadata(to) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Migrated::Moved),
        Err(e) => Err(e),
        Ok(meta) if meta.is_file() && same_file_contents_and_mode(from, to, &meta) => {
            Ok(Migrated::Deduplicated)
        }
        Ok(_) => Ok(Migrated::Conflict),
    }
}

/// Publish without replacing an entry that appeared after the destination
/// check. A retry can finish deduplication if removing the legacy file fails.
fn relocate(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {
            // Cross-device moves and filesystems without hard links.
            let parent = to
                .parent()
                .ok_or_else(|| std::io::Error::other("missing destination directory"))?;
            let tmp = tempfile::NamedTempFile::new_in(parent)?;
            fs::copy(from, tmp.path())?;
            tmp.persist_noclobber(to)?;
        }
    }
    fs::remove_file(from)
}

/// Canonical targets of every symlink in the working tree (tracked or
/// untracked, not ignored), wherever it lives: a skill entry, a hooks path, a
/// docs alias. Moving a target would leave each of them dangling.
fn repo_symlink_targets(workspace: &Path) -> HashSet<(PathBuf, PathBuf)> {
    let mut targets = HashSet::new();
    let listed = crate::git_utils::is_git_repo(workspace)
        .then(|| {
            crate::git_utils::git_run(
                workspace,
                &[
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                ],
            )
            .ok()
            .filter(|out| out.status.success())
        })
        .flatten();
    if let Some(out) = listed {
        for rel in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let path = workspace.join(String::from_utf8_lossy(rel).as_ref());
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()) {
                targets.extend(path.canonicalize().ok().map(|t| (path, t)));
            }
        }
        return targets;
    }
    let mut dirs = vec![workspace.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                targets.extend(path.canonicalize().ok().map(|t| (path, t)));
            } else if kind.is_dir()
                && !matches!(entry.file_name().to_str(), Some(".git" | "node_modules" | "target"))
            {
                dirs.push(path);
            }
        }
    }
    targets
}

/// Collect command targets once, following linked namespaces without revisiting cycles.
fn command_targets(workspace: &Path) -> HashSet<PathBuf> {
    let mut targets = HashSet::new();
    let mut visited = HashSet::new();
    let mut dirs = vec![workspace.join(".claude/commands")];
    while let Some(dir) = dirs.pop() {
        let Ok(dir) = dir.canonicalize() else {
            continue;
        };
        if !visited.insert(dir.clone()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                targets.extend(path.canonicalize().ok());
            }
        }
    }
    targets
}

fn git_ignore_hold(workspace: &Path, from: &str, to: &str) -> Result<Option<Migrated>, String> {
    use crate::git_utils::git_run;
    let lookup = [
        "--literal-pathspecs",
        "ls-files",
        "--error-unmatch",
        "--",
        from,
    ];
    let tracked = git_run(workspace, &lookup)
        .map_err(|err| format!("Cannot read the Git index for {from}: {err}"))?;
    let (path, hold) = match tracked.status.code() {
        Some(0) => (to, Migrated::KeptIgnoredDestination),
        Some(1) => (from, Migrated::KeptIgnoredSource),
        _ if !crate::git_utils::is_git_repo(workspace) => return Ok(None),
        _ => {
            return Err(format!(
                "Cannot read the Git index for {from}: {}",
                String::from_utf8_lossy(&tracked.stderr)
            ))
        }
    };
    let ignored = git_run(workspace, &["check-ignore", "-q", "--", path])
        .map_err(|err| format!("Cannot check Git ignore rules for {path}: {err}"))?;
    match ignored.status.code() {
        Some(0) => Ok(Some(hold)),
        Some(1) => Ok(None),
        _ => Err(format!(
            "Cannot check Git ignore rules for {path}: {}",
            String::from_utf8_lossy(&ignored.stderr)
        )),
    }
}

fn same_file_contents_and_mode(a: &Path, b: &Path, dest: &fs::Metadata) -> bool {
    if !fs::metadata(a).is_ok_and(|src| src.permissions() == dest.permissions()) {
        return false;
    }
    match (fs::read(a), fs::read(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether a Claude Code settings file in the workspace names `rel`
/// (e.g. `.loom/hooks/guard-readonly-dirs.sh`). A hook command is a shell
/// string, so the honest test is the substring — the same one `hook_wiring`'s
/// `is_wired` applies. Unreadable or absent files name nothing.
fn named_in_claude_settings(workspace: &Path, rel: &str) -> bool {
    ["settings.json", "settings.local.json"]
        .into_iter()
        .filter_map(|file| fs::read_to_string(workspace.join(".claude").join(file)).ok())
        .any(|text| text.contains(rel))
}

/// What the clean sweep is allowed to do with one destination file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// Loom owns this path — the sweep may delete it.
    Loom,
    /// The repo declared this path repo-owned in `.loom/resync-ignore`.
    DeclaredRepoOwned,
    /// No ownership evidence either way — preserve conservatively.
    Unknown,
}

/// Ownership evidence gathered from a workspace, built once per init run.
#[derive(Debug, Default)]
pub struct OwnershipBoundary {
    /// `.loom/`-relative paths pinned in `.loom/resync-ignore`
    /// (e.g. `hooks/post-worktree.sh`).
    pinned: HashSet<String>,
    /// Repo-relative paths from `.loom/install-metadata.json`'s
    /// `installed_files` (e.g. `.loom/scripts/worktree.sh`).
    installed: HashSet<String>,
}

impl OwnershipBoundary {
    /// Read `.loom/resync-ignore` and `.loom/install-metadata.json` from
    /// `workspace`. Missing or unparseable files simply contribute no
    /// evidence — this never fails, and never blocks an install.
    pub fn load(workspace: &Path) -> Self {
        let loom = workspace.join(".loom");
        Self {
            pinned: parse_resync_ignore(&loom.join("resync-ignore")),
            installed: parse_installed_files(&loom.join("install-metadata.json")),
        }
    }

    /// Classify one repo-relative destination path (e.g.
    /// `.loom/hooks/post-worktree.sh`).
    ///
    /// `shipped_now` is `true` when the current `defaults/` tree ships a file
    /// at the corresponding source path; such a file is Loom's regardless of
    /// any pin, because the copy step re-writes it moments later either way
    /// (a pin on a shipped path is a *resync* concern, handled by
    /// `resync-installed.sh`, not a deletion concern).
    pub fn classify(&self, rel_path: &str, shipped_now: bool) -> Ownership {
        if shipped_now {
            return Ownership::Loom;
        }
        if self.is_declared_repo_owned(rel_path) {
            return Ownership::DeclaredRepoOwned;
        }
        if self.installed.contains(rel_path) {
            return Ownership::Loom;
        }
        Ownership::Unknown
    }

    /// True when `rel_path` (repo-relative, e.g. `.loom/hooks/foo.sh`) is
    /// pinned in `.loom/resync-ignore`.
    pub fn is_declared_repo_owned(&self, rel_path: &str) -> bool {
        let key = rel_path.strip_prefix(".loom/").unwrap_or(rel_path);
        self.pinned.contains(key)
    }

    /// Whether the reinstall discarded a pinned edit at `rel_path`
    /// (issue #16917).
    ///
    /// A pin on a path the current `defaults/` tree ships does not reach
    /// [`Ownership::DeclaredRepoOwned`]: [`Self::classify`] answers signal 1
    /// first, the sweep removes the file and the copy step writes the shipped
    /// bytes back over it. The pin still holds against `resync-installed.sh`
    /// between installs, so the loss is easy to miss — this reports it.
    /// `installed` is the copy the sweep is about to remove and `shipped` its
    /// `defaults/` source; true only when the installed copy is a regular
    /// file whose bytes differ from the shipped ones, so a refresh that
    /// rewrites identical content says nothing.
    pub fn discarded_pin_edit(&self, rel_path: &str, installed: &Path, shipped: &Path) -> bool {
        self.is_declared_repo_owned(rel_path) && files_differ(installed, shipped)
    }
}

/// Whether the installed copy `installed` is a regular file holding different
/// bytes than `shipped`. Anything else — a missing file, a directory, a FIFO
/// or an unreadable one — does not differ: a discarded-edit warning names only
/// what it can show. `shipped` is read through a symlink, since that is the
/// bytes the refresh writes.
fn files_differ(installed: &Path, shipped: &Path) -> bool {
    if !installed.is_file() {
        return false;
    }
    match (fs::read(installed), fs::read(shipped)) {
        (Ok(installed), Ok(shipped)) => installed != shipped,
        _ => false,
    }
}

/// Parse `.loom/resync-ignore`: one `.loom/`-relative path per line, `#`
/// comments and blank lines ignored. Mirrors `is_ignored()` in
/// `defaults/scripts/resync-installed.sh` (exact match, no globbing) so the
/// two readers can never disagree about what a line means. A `.loom/` prefix
/// is tolerated and stripped, since that is the form operators see in
/// installer output. `pub(super)`: linked install mode refuses a consumer
/// that still carries a pin (`init::linked::consumer`, #16399).
pub(super) fn parse_resync_ignore(path: &Path) -> HashSet<String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    contents
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.strip_prefix("./")
                .unwrap_or(line)
                .strip_prefix(".loom/")
                .unwrap_or(line)
                .to_string()
        })
        .collect()
}

/// Parse `installed_files` out of `.loom/install-metadata.json`.
///
/// An absent file, unreadable JSON, or an **empty** array all yield an empty
/// set — "no record", not "Loom owns nothing". `write_install_metadata`
/// writes a stub with an empty `installed_files` (the shell installer later
/// overwrites it with the real list), so an empty array genuinely carries no
/// information and must not be read as an ownership claim.
fn parse_installed_files(path: &Path) -> HashSet<String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return HashSet::new();
    };
    value
        .get("installed_files")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn workspace_with(resync_ignore: Option<&str>, metadata: Option<&str>) -> TempDir {
        let tmp = TempDir::new().unwrap();
        let loom = tmp.path().join(".loom");
        fs::create_dir_all(&loom).unwrap();
        if let Some(body) = resync_ignore {
            fs::write(loom.join("resync-ignore"), body).unwrap();
        }
        if let Some(body) = metadata {
            fs::write(loom.join("install-metadata.json"), body).unwrap();
        }
        tmp
    }

    #[test]
    fn missing_files_yield_no_evidence() {
        let tmp = TempDir::new().unwrap();
        let boundary = OwnershipBoundary::load(tmp.path());
        assert_eq!(boundary.classify(".loom/hooks/post-worktree.sh", false), Ownership::Unknown);
    }

    #[test]
    fn resync_ignore_pin_declares_repo_ownership() {
        let tmp = workspace_with(Some("# a repo-owned hook\nhooks/post-worktree.sh\n\n"), None);
        let boundary = OwnershipBoundary::load(tmp.path());
        assert!(boundary.is_declared_repo_owned(".loom/hooks/post-worktree.sh"));
        assert_eq!(
            boundary.classify(".loom/hooks/post-worktree.sh", false),
            Ownership::DeclaredRepoOwned
        );
        // A different path in the same directory is unaffected.
        assert_eq!(boundary.classify(".loom/hooks/other.sh", false), Ownership::Unknown);
    }

    #[test]
    fn resync_ignore_tolerates_a_loom_prefix() {
        let tmp = workspace_with(Some(".loom/hooks/post-worktree.sh\n"), None);
        let boundary = OwnershipBoundary::load(tmp.path());
        assert!(boundary.is_declared_repo_owned(".loom/hooks/post-worktree.sh"));
    }

    #[test]
    fn installed_files_record_makes_a_path_loom_owned() {
        let tmp =
            workspace_with(None, Some(r#"{"installed_files": [".loom/scripts/retired.sh"]}"#));
        let boundary = OwnershipBoundary::load(tmp.path());
        assert_eq!(boundary.classify(".loom/scripts/retired.sh", false), Ownership::Loom);
        assert_eq!(
            boundary.classify(".loom/scripts/never-installed.sh", false),
            Ownership::Unknown
        );
    }

    #[test]
    fn empty_installed_files_is_no_record_not_an_ownership_claim() {
        let tmp = workspace_with(None, Some(r#"{"installed_files": []}"#));
        let boundary = OwnershipBoundary::load(tmp.path());
        assert_eq!(boundary.classify(".loom/scripts/anything.sh", false), Ownership::Unknown);
    }

    #[test]
    fn malformed_metadata_is_treated_as_no_record() {
        let tmp = workspace_with(None, Some("{not json"));
        let boundary = OwnershipBoundary::load(tmp.path());
        assert_eq!(boundary.classify(".loom/scripts/anything.sh", false), Ownership::Unknown);
    }

    #[test]
    fn a_currently_shipped_path_is_always_loom_owned() {
        // Even a pinned path: the copy step rewrites it moments later, so the
        // pin cannot protect it from the clean-then-copy cycle and pretending
        // otherwise would only make the report lie.
        let tmp = workspace_with(Some("hooks/guard-destructive.sh\n"), None);
        let boundary = OwnershipBoundary::load(tmp.path());
        assert_eq!(boundary.classify(".loom/hooks/guard-destructive.sh", true), Ownership::Loom);
    }

    #[test]
    fn a_pinned_shipped_path_is_reported_when_its_edit_was_discarded() {
        // Issue #16917: the pin cannot hold against the clean-then-copy
        // refresh. The file is back on disk afterwards as if nothing happened,
        // so the edit that went missing with it is what gets reported.
        let tmp = workspace_with(Some("roles/README.md\n"), None);
        let ws = tmp.path();
        let shipped = ws.join("defaults/roles/README.md");
        let installed = ws.join(".loom/roles/README.md");
        put(&shipped, "shipped");
        put(&installed, "local edit");
        let boundary = OwnershipBoundary::load(ws);

        assert_eq!(
            boundary.classify(".loom/roles/README.md", true),
            Ownership::Loom,
            "the classification itself does not change"
        );
        assert!(
            boundary.discarded_pin_edit(".loom/roles/README.md", &installed, &shipped),
            "a pinned copy that differs from the shipped bytes was discarded"
        );
    }

    #[test]
    fn a_pinned_shipped_path_matching_the_shipped_bytes_is_not_reported() {
        // The refresh rewrote identical content: nothing was lost, so the
        // warning naming a lost edit stays quiet.
        let tmp = workspace_with(Some("roles/README.md\n"), None);
        let ws = tmp.path();
        let shipped = ws.join("defaults/roles/README.md");
        let installed = ws.join(".loom/roles/README.md");
        put(&shipped, "shipped");
        put(&installed, "shipped");
        let boundary = OwnershipBoundary::load(ws);

        assert!(!boundary.discarded_pin_edit(".loom/roles/README.md", &installed, &shipped));
    }

    #[test]
    fn a_pin_on_a_path_defaults_does_not_ship_is_never_reported_as_discarded() {
        // Not shipped: classify answers DeclaredRepoOwned, the sweep leaves the
        // file alone, and there is no discarded edit to report.
        let tmp = workspace_with(Some("roles/local.md\n"), None);
        let ws = tmp.path();
        let installed = ws.join(".loom/roles/local.md");
        put(&installed, "repo-owned");
        let boundary = OwnershipBoundary::load(ws);

        assert!(!boundary.discarded_pin_edit(
            ".loom/roles/local.md",
            &installed,
            &ws.join("defaults/roles/local.md")
        ));
    }

    #[test]
    fn an_unpinned_edit_is_not_reported_as_a_discarded_pin() {
        // No pin, nothing was promised: an unpinned local edit is the
        // documented overwrite-on-reinstall, not a pin that failed to hold.
        let tmp = workspace_with(None, None);
        let ws = tmp.path();
        let shipped = ws.join("defaults/roles/README.md");
        let installed = ws.join(".loom/roles/README.md");
        put(&shipped, "shipped");
        put(&installed, "local edit");
        let boundary = OwnershipBoundary::load(ws);

        assert!(!boundary.discarded_pin_edit(".loom/roles/README.md", &installed, &shipped));
    }

    // ---- Migration to `.loom-project/` (issue #16396) ----

    use super::{migrate_repo_owned_to_project, Migrated, Migration};

    /// A workspace whose `defaults/` ships `hooks/guard.sh` and `roles/builder.md`
    /// (and nothing else), so every other top-level file in those two managed
    /// directories is repo-owned.
    fn workspace_with_shipped() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path();
        let defaults = ws.join("defaults");
        fs::create_dir_all(defaults.join("hooks")).unwrap();
        fs::create_dir_all(defaults.join("roles")).unwrap();
        fs::write(defaults.join(".loom-hook-role-files"), "hooks/guard.sh\nroles/builder.md\n")
            .unwrap();
        fs::write(defaults.join("hooks").join("guard.sh"), "shipped guard").unwrap();
        fs::write(defaults.join("roles").join("builder.md"), "shipped role").unwrap();
        fs::create_dir_all(ws.join(".loom").join("hooks")).unwrap();
        fs::create_dir_all(ws.join(".loom").join("roles")).unwrap();
        (tmp, defaults)
    }

    fn put(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn body(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn migrate(ws: &Path, defaults: &Path) -> Vec<Migration> {
        migrate_repo_owned_to_project(ws, defaults, &OwnershipBoundary::load(ws)).unwrap()
    }

    #[test]
    fn incomplete_source_leaves_installed_files_in_place() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/guard.sh"), "installed guard");
        put(&ws.join(".loom/hooks/post-worktree.sh"), "repo hook");
        put(&ws.join(".loom/roles/my-role.md"), "repo role");
        fs::remove_file(defaults.join("hooks/guard.sh")).unwrap();

        let done = migrate(ws, &defaults);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].from, ".loom/roles/my-role.md");
        assert_eq!(body(&ws.join(".loom/hooks/guard.sh")), "installed guard");
        assert_eq!(body(&ws.join(".loom/hooks/post-worktree.sh")), "repo hook");

        fs::remove_file(defaults.join(".loom-hook-role-files")).unwrap();
        put(&ws.join(".loom/roles/another.md"), "second role");
        assert!(migrate(ws, &defaults).is_empty());
        assert_eq!(body(&ws.join(".loom/roles/another.md")), "second role");
    }

    #[test]
    fn migration_moves_unshipped_hooks_and_roles_and_leaves_shipped_ones() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/guard.sh"), "old shipped bytes");
        put(&ws.join(".loom/hooks/post-worktree.sh"), "repo hook");
        put(&ws.join(".loom/roles/builder.md"), "old shipped role");
        put(&ws.join(".loom/roles/my-role.md"), "custom role");
        put(&ws.join(".loom/roles/my-role.json"), r#"{"suggestedModel":"opus"}"#);
        fs::create_dir_all(defaults.join("hooks/tests")).unwrap();
        fs::create_dir_all(ws.join(".loom/hooks/tests")).unwrap();
        put(&ws.join(".loom/hooks/tests/keep.sh"), "shipped test tree is a directory");

        let done = migrate(ws, &defaults);

        let sorted = |v: Vec<Migration>| {
            let mut v = v;
            v.sort_by(|a, b| a.from.cmp(&b.from));
            v
        };
        assert_eq!(
            sorted(done),
            vec![
                Migration {
                    from: ".loom/hooks/post-worktree.sh".into(),
                    to: ".loom-project/hooks/post-worktree.sh".into(),
                    outcome: Migrated::Moved
                },
                Migration {
                    from: ".loom/roles/my-role.json".into(),
                    to: ".loom-project/roles/my-role.json".into(),
                    outcome: Migrated::Moved
                },
                Migration {
                    from: ".loom/roles/my-role.md".into(),
                    to: ".loom-project/roles/my-role.md".into(),
                    outcome: Migrated::Moved
                },
            ]
        );
        // Moved, byte for byte, and gone from the managed directory.
        assert_eq!(body(&ws.join(".loom-project/hooks/post-worktree.sh")), "repo hook");
        assert!(!ws.join(".loom/hooks/post-worktree.sh").exists());
        assert_eq!(body(&ws.join(".loom-project/roles/my-role.md")), "custom role");
        assert!(!ws.join(".loom/roles/my-role.md").exists());
        // A shipped file is Loom's: untouched, wherever it lives.
        assert_eq!(body(&ws.join(".loom/hooks/guard.sh")), "old shipped bytes");
        assert_eq!(body(&ws.join(".loom/roles/builder.md")), "old shipped role");
        assert!(!ws.join(".loom-project/hooks/guard.sh").exists());
        assert!(!ws.join(".loom-project/roles/builder.md").exists());
        // Subdirectories are not the migration's to walk.
        assert_eq!(body(&ws.join(".loom/hooks/tests/keep.sh")), "shipped test tree is a directory");
    }

    #[test]
    fn migration_keeps_its_mode_and_is_idempotent() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        let hook = ws.join(".loom/hooks/post-worktree.sh");
        put(&hook, "#!/bin/bash\necho hi\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert_eq!(migrate(ws, &defaults).len(), 1);
        let moved = ws.join(".loom-project/hooks/post-worktree.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&moved).unwrap().permissions().mode() & 0o111,
                0o111,
                "a hook must still be executable where the resolvers now look"
            );
        }

        // Second run: nothing left to move, nothing reported, nothing touched.
        assert!(migrate(ws, &defaults).is_empty());
        assert_eq!(body(&moved), "#!/bin/bash\necho hi\n");
    }

    #[test]
    fn migration_skips_a_file_the_previous_manifest_attributes_to_loom() {
        // A stale Loom file the clean sweep retires is not the repo's to keep.
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/old-loom-hook.sh"), "retired upstream");
        put(
            &ws.join(".loom/install-metadata.json"),
            r#"{"installed_files": [".loom/hooks/old-loom-hook.sh"]}"#,
        );
        assert!(migrate(ws, &defaults).is_empty());
        assert!(ws.join(".loom/hooks/old-loom-hook.sh").is_file());
        assert!(!ws.join(".loom-project").exists());
    }

    #[test]
    fn migration_drops_a_legacy_copy_that_duplicates_the_new_one() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/post-worktree.sh"), "same");
        put(&ws.join(".loom-project/hooks/post-worktree.sh"), "same");

        let done = migrate(ws, &defaults);

        assert_eq!(
            done,
            vec![Migration {
                from: ".loom/hooks/post-worktree.sh".into(),
                to: ".loom-project/hooks/post-worktree.sh".into(),
                outcome: Migrated::Deduplicated
            }]
        );
        assert!(!ws.join(".loom/hooks/post-worktree.sh").exists());
        assert_eq!(body(&ws.join(".loom-project/hooks/post-worktree.sh")), "same");
        assert!(migrate(ws, &defaults).is_empty(), "settled: a rerun has nothing to do");
    }

    #[test]
    fn migration_keeps_destination_links_and_different_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        let legacy = ws.join(".loom/roles/team.md");
        let project = ws.join(".loom-project/roles/team.md");
        put(&legacy, "prompt");
        fs::create_dir_all(project.parent().unwrap()).unwrap();
        symlink(&legacy, &project).unwrap();
        let other = ws.join(".loom/roles/other.md");
        put(&other, "other");
        symlink("missing", project.with_file_name("other.md")).unwrap();
        let hook = ws.join(".loom/hooks/post-worktree.sh");
        let project_hook = ws.join(".loom-project/hooks/post-worktree.sh");
        put(&hook, "hook");
        put(&project_hook, "hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&project_hook, fs::Permissions::from_mode(0o644)).unwrap();
        let done = migrate(ws, &defaults);
        assert_eq!(done.len(), 3);
        assert!(done.iter().all(|m| m.outcome == Migrated::Conflict));
        assert!(project.is_symlink() && legacy.is_file() && other.is_file());
        assert!(project.with_file_name("other.md").is_symlink());
        assert_eq!(body(&project), "prompt");
        assert_eq!(fs::metadata(hook).unwrap().permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn migration_keeps_files_when_the_project_directory_links_back_to_legacy() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/roles/team.md"), "prompt");
        fs::create_dir(ws.join(".loom-project")).unwrap();
        std::os::unix::fs::symlink("../.loom/roles", ws.join(".loom-project/roles")).unwrap();
        assert!(migrate(ws, &defaults).is_empty());
        assert_eq!(body(&ws.join(".loom-project/roles/team.md")), "prompt");
    }

    #[test]
    fn migration_keeps_tracked_files_when_git_would_ignore_the_replacement() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".gitignore"), ".loom-project/\n");
        put(&ws.join(".loom/hooks/post-worktree.sh"), "hook");
        put(&ws.join(".loom/roles/team.md"), "prompt");
        put(&ws.join(".loom-project/roles/team.md"), "prompt");
        for args in [
            &["init", "-q"][..],
            &["add", "--", ".loom/hooks", ".loom/roles"],
        ] {
            assert!(crate::git_utils::git_run(ws, args)
                .unwrap()
                .status
                .success());
        }
        let done = migrate(ws, &defaults);
        assert_eq!(done.len(), 2);
        assert!(done
            .iter()
            .all(|m| m.outcome == Migrated::KeptIgnoredDestination));
        assert_eq!(body(&ws.join(".loom/hooks/post-worktree.sh")), "hook");
        assert_eq!(body(&ws.join(".loom/roles/team.md")), "prompt");
        assert!(!ws.join(".loom-project/hooks/post-worktree.sh").exists());
    }

    #[test]
    fn migration_preserves_git_ignored_local_extensions() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        let paths = [".loom/hooks/post-worktree.sh", ".loom/roles/local.md"];
        put(&ws.join(".gitignore"), paths[0]);
        put(&ws.join(".loom/roles/.gitignore"), "*.md\n");
        let git = |args: &[&str]| crate::git_utils::git_run(ws, args).unwrap();
        assert!(git(&["init", "-q"]).status.success());
        for path in paths {
            put(&ws.join(path), "local");
        }
        put(&ws.join(".loom/roles/team.md"), "public");

        assert!(git(&["add", "-f", ".loom/roles/team.md"]).status.success());
        assert!(git(&["add", ".loom/roles/.gitignore"]).status.success());

        migrate(ws, &defaults);

        for path in paths {
            assert_eq!(body(&ws.join(path)), "local");
            assert!(!ws.join(path.replace(".loom/", ".loom-project/")).exists());
            assert!(git(&["check-ignore", "-q", "--", path]).status.success());
        }
        assert_eq!(body(&ws.join(".loom/roles/.gitignore")), "*.md\n");
        assert!(git(&["add", "-A", "--", ".loom/roles", ".loom-project/roles"])
            .status
            .success());
        let replacement = git(&["show", ":.loom-project/roles/team.md"]);
        assert!(replacement.status.success());
        assert_eq!(replacement.stdout, b"public");
    }

    #[test]
    fn migration_preserves_markdown_links_into_and_out_of_role_prompts() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        let git = |args: &[&str]| crate::git_utils::git_run(ws, args).unwrap();
        assert!(git(&["init", "-q"]).status.success());
        put(&ws.join("guide/README.md"), "[Runbook](../.loom/roles/incoming.md#team)");
        put(&ws.join(".loom/roles/incoming.md"), "team instructions");
        put(&ws.join(".loom/roles/builder.md"), "managed");
        put(&ws.join(".loom/docs/handbook.md"), "handbook");
        put(&ws.join(".loom/hooks/team.sh"), "team hook");
        put(
            &ws.join(".loom/roles/outgoing.md"),
            "[Builder](builder.md), [handbook](../docs/handbook.md), [hook](../hooks/team.sh)",
        );
        put(
            &ws.join(".loom/roles/mobile.md"),
            "[external](https://example.org/) and [anchor](#here)",
        );
        assert!(git(&["add", "."]).status.success());

        for _ in 0..2 {
            let done = migrate(ws, &defaults);
            assert!(ws.join(".loom/roles/incoming.md").is_file(), "{done:?}");
            assert!(ws.join(".loom/roles/outgoing.md").is_file(), "{done:?}");
            assert!(ws.join(".loom/hooks/team.sh").is_file(), "{done:?}");
            assert!(ws.join(".loom-project/roles/mobile.md").is_file());
        }
    }

    #[test]
    fn migration_preserves_repository_symlinks_and_readme_links_to_hooks() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        let git = |args: &[&str]| crate::git_utils::git_run(ws, args).unwrap();
        assert!(git(&["init", "-q"]).status.success());
        put(&ws.join(".loom/roles/team.md"), "team prompt");
        put(&ws.join(".loom/roles/mobile.md"), "independent");
        put(&ws.join(".loom/hooks/post-commit.sh"), "team hook");
        put(&ws.join(".loom/hooks/post-worktree.sh"), "docs hook");
        put(&ws.join("README.md"), "[hook](.loom/hooks/post-worktree.sh)");
        fs::create_dir_all(ws.join(".agents/skills/team")).unwrap();
        fs::create_dir_all(ws.join(".githooks")).unwrap();
        std::os::unix::fs::symlink(
            "../../../.loom/roles/team.md",
            ws.join(".agents/skills/team/SKILL.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../.loom/hooks/post-commit.sh",
            ws.join(".githooks/post-commit"),
        )
        .unwrap();
        assert!(git(&["add", "."]).status.success());

        for _ in 0..2 {
            let done = migrate(ws, &defaults);
            assert!(ws.join(".agents/skills/team/SKILL.md").exists(), "{done:?}");
            assert!(ws.join(".githooks/post-commit").exists(), "{done:?}");
            assert!(ws.join(".loom/hooks/post-worktree.sh").is_file(), "{done:?}");
            assert!(ws.join(".loom-project/roles/mobile.md").is_file(), "{done:?}");
        }
    }

    #[test]
    fn migration_keeps_hooks_with_repo_helpers_and_roles_with_aliases() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/post-worktree.sh"), "hook");
        put(&ws.join(".loom/hooks/lib/setup.sh"), "helper");
        put(&ws.join(".loom/roles/team.md"), "team prompt");
        std::os::unix::fs::symlink("team.md", ws.join(".loom/roles/qa.md")).unwrap();
        let first = migrate(ws, &defaults);
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|m| m.outcome == Migrated::KeptLayout));
        assert_eq!(body(&ws.join(".loom/hooks/lib/setup.sh")), "helper");
        assert_eq!(body(&ws.join(".loom/roles/qa.md")), "team prompt");
        // A second run changes nothing and the alias still opens the prompt.
        assert!(migrate(ws, &defaults)
            .iter()
            .all(|m| m.outcome == Migrated::KeptLayout));
        assert_eq!(body(&ws.join(".loom/roles/qa.md")), "team prompt");
    }

    #[test]
    fn migration_preserves_a_registered_slash_command_alias() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        for (name, command, target) in [
            ("team", "loom/other.md", "../../../.loom/roles/team.md"),
            ("nested", "team/tools/alias.md", "../../../../.loom/roles/nested.md"),
            ("top", "top.md", "../../.loom/roles/top.md"),
        ] {
            put(&ws.join(format!(".loom/roles/{name}.md")), name);
            let cmd = ws.join(".claude/commands").join(command);
            fs::create_dir_all(cmd.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &cmd).unwrap();
        }
        let migrated = migrate(ws, &defaults);
        assert_eq!(migrated.len(), 3);
        assert!(migrated
            .iter()
            .all(|m| m.outcome == Migrated::KeptRegistered));
        assert_eq!(body(&ws.join(".claude/commands/loom/other.md")), "team");
        assert_eq!(body(&ws.join(".claude/commands/team/tools/alias.md")), "nested");
        assert_eq!(body(&ws.join(".claude/commands/top.md")), "top");
    }

    #[test]
    fn migration_never_overwrites_a_differing_file_and_reports_the_conflict() {
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/post-worktree.sh"), "legacy edit");
        put(&ws.join(".loom-project/hooks/post-worktree.sh"), "newer edit");

        let done = migrate(ws, &defaults);

        assert_eq!(
            done,
            vec![Migration {
                from: ".loom/hooks/post-worktree.sh".into(),
                to: ".loom-project/hooks/post-worktree.sh".into(),
                outcome: Migrated::Conflict
            }]
        );
        assert_eq!(body(&ws.join(".loom/hooks/post-worktree.sh")), "legacy edit");
        assert_eq!(body(&ws.join(".loom-project/hooks/post-worktree.sh")), "newer edit");
    }

    #[test]
    fn migration_leaves_a_pinned_file_where_it_is_and_says_so() {
        // A pin is a per-path contract. A retired hook a repo pinned to keep
        // its fork of, for instance, is wired to that path by name; moving it
        // would break the wiring and leave the pin dead. Reported, not moved.
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/pinned.sh"), "fork");
        put(&ws.join(".loom/resync-ignore"), "hooks/pinned.sh\n");

        let done = migrate(ws, &defaults);

        assert_eq!(
            done,
            vec![Migration {
                from: ".loom/hooks/pinned.sh".into(),
                to: ".loom-project/hooks/pinned.sh".into(),
                outcome: Migrated::KeptPinned
            }]
        );
        assert_eq!(body(&ws.join(".loom/hooks/pinned.sh")), "fork");
        assert!(!ws.join(".loom-project/hooks").exists());
    }

    #[test]
    fn migration_leaves_a_file_a_claude_settings_command_names_and_says_so() {
        // The readonly-dirs template wires its copy by literal path. Move the
        // file and that command points at nothing: a guard that silently
        // stops firing. Its sibling may also be needed at runtime.
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        put(&ws.join(".loom/hooks/guard-readonly-dirs.sh"), "#!/bin/bash\n# customized\n");
        put(&ws.join(".loom/hooks/post-worktree.sh"), "nothing names this one");
        let settings = r#"{"hooks":{"PreToolUse":[{"matcher":"Edit|Write","hooks":[
        {"type":"command","command":".loom/hooks/guard-readonly-dirs.sh"}]}]}}"#;
        put(&ws.join(".claude/settings.json"), settings);

        let mut done = migrate(ws, &defaults);
        done.sort_by(|a, b| a.from.cmp(&b.from));

        assert_eq!(
            done,
            vec![
                Migration {
                    from: ".loom/hooks/guard-readonly-dirs.sh".into(),
                    to: ".loom-project/hooks/guard-readonly-dirs.sh".into(),
                    outcome: Migrated::KeptReferenced
                },
                Migration {
                    from: ".loom/hooks/post-worktree.sh".into(),
                    to: ".loom-project/hooks/post-worktree.sh".into(),
                    outcome: Migrated::KeptLayout
                },
            ]
        );
        assert_eq!(
            body(&ws.join(".loom/hooks/guard-readonly-dirs.sh")),
            "#!/bin/bash\n# customized\n"
        );
        assert!(ws.join(".loom/hooks/post-worktree.sh").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn migration_leaves_a_symlinked_managed_directory_alone() {
        // Linked install mode (epic #16387): `.loom/hooks` is a symlink into a
        // read-only tree. Nothing may be written into or removed from it.
        let (tmp, defaults) = workspace_with_shipped();
        let ws = tmp.path();
        let install = tmp.path().join("link-root/hooks");
        fs::create_dir_all(&install).unwrap();
        put(&install.join("post-worktree.sh"), "not this repo's");
        fs::remove_dir(ws.join(".loom/hooks")).unwrap();
        std::os::unix::fs::symlink(&install, ws.join(".loom/hooks")).unwrap();
        let before = fs::read_dir(&install).unwrap().count();

        assert!(migrate(ws, &defaults).is_empty());

        assert_eq!(fs::read_dir(&install).unwrap().count(), before);
        assert!(install.join("post-worktree.sh").is_file());
        assert!(!ws.join(".loom-project/hooks").exists());
    }

    // ---- Rust/shell `resync-ignore` parser parity (issue #6161, AC #3) ----
    //
    // `parse_resync_ignore()`'s own doc comment claims it "mirrors `is_ignored()`
    // in `defaults/scripts/resync-installed.sh` ... so the two readers can never
    // disagree". This is a DRIFT GUARD in the same spirit as
    // `init::retired::tests::test_rust_and_shell_allowlists_in_sync` (which
    // cross-checks a different Rust/shell pair) — except `is_ignored()` is a
    // *function*, not static data, so instead of parsing it into a comparable
    // set this test runs the REAL shell function (extracted verbatim from the
    // production script, not reimplemented) against the same fixture and
    // compares its exit status to the Rust classifier's answer.

    use std::path::PathBuf;
    use std::process::Command;

    /// Absolute path to the real `defaults/scripts/resync-installed.sh` in
    /// this checkout, or `None` when this is not a source checkout (e.g. a
    /// vendored copy of just the `loom-daemon` crate with no sibling
    /// `defaults/` tree) — mirrors `build_slot::tests::bash_helper()`.
    fn resync_installed_sh() -> Option<PathBuf> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("defaults/scripts/resync-installed.sh");
        p.is_file().then_some(p)
    }

    /// Run the ACTUAL `is_ignored()` function body extracted out of
    /// `resync-installed.sh` (never a reimplementation) against `ignore_file`,
    /// checking `rel`. Returns `true` when the shell function reports the
    /// path ignored (its exit status 0).
    fn shell_is_ignored(script: &Path, ignore_file: &Path, rel: &str) -> bool {
        // `is_ignored()` reads the global `$IGNORE_FILE`, so this driver sets
        // it directly rather than reconstructing resync-installed.sh's own
        // `WRITE_ROOT`-derived computation of that path — the function under
        // test never notices the difference.
        let driver = r#"
            set -euo pipefail
            SCRIPT="$1"; IGNORE_FILE="$2"; REL="$3"
            # is_ignored() reads and writes the SEEN_RELS/PIN_HIT indexed
            # arrays (used as sets, #7730/#7749) that resync-installed.sh
            # declares at module scope so report_dead_pins() can see every
            # call this run made. Extracting only the function body (below)
            # loses those top-level `SEEN_RELS=()`/`PIN_HIT=()` lines, but no
            # preamble is needed here: `SEEN_RELS+=(...)`/`PIN_HIT+=(...)`
            # auto-vivify an unset name as an indexed array on first use, on
            # both bash 3.2 and bash 5+, so the extracted function body works
            # standalone with no redeclaration.
            # Extract only the is_ignored() function body from the real
            # script (first line matching its signature through the next
            # line that is exactly a closing brace) and source it — this
            # exercises production code, not a copy of it.
            FN="$(sed -n '/^is_ignored() {/,/^}/p' "$SCRIPT")"
            if [[ -z "$FN" ]]; then
                echo "is_ignored() not found in $SCRIPT" >&2
                exit 2
            fi
            eval "$FN"
            is_ignored "$REL"
        "#;
        let status = Command::new("bash")
            .arg("-c")
            .arg(driver)
            .arg("bash") // $0
            .arg(script)
            .arg(ignore_file)
            .arg(rel)
            .status()
            .expect("run the extracted shell is_ignored()");
        match status.code() {
            Some(0) => true,
            Some(1) => false,
            other => panic!("shell_is_ignored driver failed unexpectedly: {other:?}"),
        }
    }

    fn rust_is_ignored(resync_ignore_contents: &str, rel: &str) -> bool {
        let tmp = workspace_with(Some(resync_ignore_contents), None);
        let boundary = OwnershipBoundary::load(tmp.path());
        boundary.is_declared_repo_owned(rel)
    }

    /// One fixture case: a `.loom/resync-ignore` body, a checked path, and
    /// whether the two parsers are expected to currently AGREE it is ignored.
    struct Case {
        label: &'static str,
        resync_ignore: &'static str,
        rel: &'static str,
        expect_ignored: bool,
    }

    /// Cases both parsers are expected to agree on today: exact match with no
    /// globbing, `#`-comment stripping, leading/trailing whitespace trimming,
    /// blank lines skipped, and a non-matching path never ignored. These use
    /// the "natural" un-prefixed label form that `resync-installed.sh` itself
    /// passes as `rel` for the hooks/scripts/roles/docs/bin surfaces (see
    /// `sync_one` call sites), which is also the form
    /// `is_declared_repo_owned`'s doc comment documents.
    fn agreement_cases() -> Vec<Case> {
        vec![
            Case {
                label: "exact match, single entry",
                resync_ignore: "hooks/post-worktree.sh\n",
                rel: "hooks/post-worktree.sh",
                expect_ignored: true,
            },
            Case {
                label: "no match against an unrelated path",
                resync_ignore: "hooks/post-worktree.sh\n",
                rel: "hooks/other.sh",
                expect_ignored: false,
            },
            Case {
                label: "comment-only line contributes no pin",
                resync_ignore: "# hooks/post-worktree.sh\n",
                rel: "hooks/post-worktree.sh",
                expect_ignored: false,
            },
            Case {
                label: "trailing comment stripped from a real pin",
                resync_ignore: "hooks/post-worktree.sh  # local override\n",
                rel: "hooks/post-worktree.sh",
                expect_ignored: true,
            },
            Case {
                label: "leading/trailing whitespace trimmed",
                resync_ignore: "   hooks/post-worktree.sh   \n",
                rel: "hooks/post-worktree.sh",
                expect_ignored: true,
            },
            Case {
                label: "blank lines are skipped, later pin still matches",
                resync_ignore: "\n\n  \nscripts/claude-wrapper.sh\n",
                rel: "scripts/claude-wrapper.sh",
                expect_ignored: true,
            },
            Case {
                label: "no globbing: a wildcard pin does not match a similarly-named path",
                resync_ignore: "hooks/*.sh\n",
                rel: "hooks/post-worktree.sh",
                expect_ignored: false,
            },
            Case {
                label: "empty ignore file has no pins",
                resync_ignore: "",
                rel: "hooks/post-worktree.sh",
                expect_ignored: false,
            },
            Case {
                label: "a same-named pin in a different directory does not match",
                resync_ignore: "scripts/post-worktree.sh\n",
                rel: "hooks/post-worktree.sh",
                expect_ignored: false,
            },
            Case {
                // `.loom/CLAUDE.md`, `.loom/biome.jsonc` and (since #8177)
                // `.loom/pricing.json` are the surfaces `resync-installed.sh`
                // itself passes to `is_ignored()` WITH the `.loom/` prefix
                // already baked into `rel` (see the `sync_one` call sites at
                // the `.loom/CLAUDE.md` restamp and the two single-file syncs)
                // — so a pin written with that same prefix is the documented,
                // already-agreeing case, not the drifted one below.
                label:
                    "a prefixed pin matches the two shell call sites that also pass a prefixed rel",
                resync_ignore: ".loom/CLAUDE.md\n",
                rel: ".loom/CLAUDE.md",
                expect_ignored: true,
            },
            Case {
                // Formerly a KNOWN, tracked divergence (issue #6515, fix
                // landed in PR #6532): a pin written in the natural
                // repo-relative form (`.loom/hooks/post-worktree.sh`, the
                // form `OwnershipBoundary`'s own doc comment shows as the
                // example) against the un-prefixed internal label
                // `resync-installed.sh` uses for the hooks/scripts/roles/
                // docs/bin surfaces. `is_ignored()` now also strips a
                // leading `./`/`.loom/` from the pin before comparing, so
                // both parsers agree this is ignored.
                label: "a repo-relative pin matches the unprefixed internal rel form (#6515)",
                resync_ignore: ".loom/hooks/post-worktree.sh\n",
                rel: "hooks/post-worktree.sh",
                expect_ignored: true,
            },
        ]
    }

    #[test]
    fn rust_and_shell_resync_ignore_parsers_agree_on_shared_fixture() {
        let Some(script) = resync_installed_sh() else {
            return; // not a source checkout; nothing to cross-check
        };

        let mut mismatches = Vec::new();
        for case in agreement_cases() {
            let rust = rust_is_ignored(case.resync_ignore, case.rel);
            let tmp = workspace_with(Some(case.resync_ignore), None);
            let shell =
                shell_is_ignored(&script, &tmp.path().join(".loom/resync-ignore"), case.rel);

            if rust != case.expect_ignored || shell != case.expect_ignored || rust != shell {
                mismatches.push(format!(
                    "[{}] rel={:?} resync_ignore={:?} -> expected={} rust={} shell={}",
                    case.label, case.rel, case.resync_ignore, case.expect_ignored, rust, shell
                ));
            }
        }

        assert!(
            mismatches.is_empty(),
            "Rust/shell resync-ignore parser disagreement (or a fixture that doesn't match \
             the documented exact-match, no-globbing semantics):\n{}",
            mismatches.join("\n")
        );
    }
}
