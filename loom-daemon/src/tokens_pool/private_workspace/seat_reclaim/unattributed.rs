//! Directories under `work/` that no clone identity record names (#17848): a
//! session's own checkout, or one with a name no clone can have. The pass
//! never touches one and evaluates the rest of the seat, after it has listed
//! what the directory holds: everything inside it, the checkouts it has
//! registered, the working tree it is configured with, and whatever its Git
//! metadata and symlinks point at elsewhere. Nothing that holds, or sits
//! inside, one of those paths is removed.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::{read_small_regular, repository};

/// The kept wording of a checkout or clone an unattributed directory holds.
pub(super) const HELD_REASON: &str = "an unattributed directory contains, owns or depends on it";

/// Bound on each Git pointer file the walk reads.
const POINTER_LIMIT: u64 = 65536;

/// The paths the volume's unattributed directories hold.
#[derive(Default)]
pub(super) struct Holdings(BTreeSet<PathBuf>);

impl Holdings {
    /// Whether removing `path`, or anything in it, could take something held:
    /// a held path is inside it, or it is inside a held path.
    pub(super) fn touches(&self, path: &Path) -> bool {
        self.0
            .iter()
            .any(|held| held.starts_with(path) || path.starts_with(held))
    }

    /// Add everything the unattributed directory `dir` holds. An error means
    /// that could not be established, so nothing on the seat may be removed.
    pub(super) fn add(&mut self, dir: &Path) -> Result<()> {
        self.hold(dir.to_path_buf())?;
        // Git's own view first: it fails on a damaged repository.
        let entries = repository::worktree_entries(dir).context("list its Git registrations")?;
        anyhow::ensure!(
            entries
                .first()
                .is_some_and(|entry| entry.path.canonicalize().ok().as_deref() == Some(dir)),
            "Git did not list its primary checkout"
        );
        for entry in &entries {
            self.hold(entry.path.clone())?;
            // `core.worktree` can give a checkout a working tree elsewhere.
            // A missing checkout has no configuration left to ask.
            if entry.path.join(".git").symlink_metadata().is_ok() {
                let top = repository::git(&entry.path, &["rev-parse", "--show-toplevel"])
                    .context("resolve its working tree")?;
                self.hold(PathBuf::from(top.strip_suffix('\n').unwrap_or(&top)))?;
            }
        }
        self.walk(dir)
    }

    /// Find what anything inside `dir` points at elsewhere: a symlink, a
    /// gitfile or `commondir`, borrowed object stores, and the checkouts
    /// registered by it or by any repository nested in it. Symlinks are never
    /// traversed.
    fn walk(&mut self, dir: &Path) -> Result<()> {
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            for entry in std::fs::read_dir(&current).context("read a directory inside it")? {
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if entry.file_name() == "alternates"
                    && current.file_name() == Some(OsStr::new("info"))
                {
                    // Of this repository's object store or a nested one's. A
                    // list that is not a regular file fails the read.
                    for store in alternates(current.parent().unwrap_or(&current))? {
                        self.hold(store)?;
                    }
                } else if kind.is_symlink() {
                    // A dangling link points at nothing a removal could take,
                    // and `dir` already holds a target inside it.
                    if let Ok(target) = path.canonicalize() {
                        if !target.starts_with(dir) {
                            self.hold(target)?;
                        }
                    }
                } else if kind.is_dir() {
                    if current.file_name() == Some(OsStr::new("worktrees"))
                        && path.join("commondir").symlink_metadata().is_ok()
                    {
                        // A registration names its checkout's gitfile. One
                        // Git cannot read is silently left out of listings.
                        let gitfile = pointer(&path.join("gitdir"), b"")?;
                        let gitfile = path.join(gitfile);
                        self.hold(gitfile.parent().unwrap_or(&gitfile).to_path_buf())?;
                    }
                    pending.push(path);
                } else if entry.file_name() == ".git" {
                    self.hold(current.join(pointer(&path, b"gitdir: ")?))?;
                } else if entry.file_name() == "commondir" && current.join("HEAD").is_file() {
                    self.hold(current.join(pointer(&path, b"")?))?;
                }
            }
        }
        Ok(())
    }

    /// Hold `path`, under its own name and its resolved one, along with every
    /// object store it borrows from, directly or through another.
    fn hold(&mut self, path: PathBuf) -> Result<()> {
        let mut pending = vec![path];
        while let Some(path) = pending.pop() {
            if let Ok(canonical) = path.canonicalize() {
                if canonical != path {
                    pending.push(canonical);
                }
            }
            if !self.0.insert(path.clone()) {
                continue;
            }
            // `path` may be an object store or a Git directory.
            for objects in [path.clone(), path.join("objects")] {
                pending.extend(alternates(&objects)?);
            }
        }
        Ok(())
    }
}

/// The object stores `objects` borrows from, none when it has no list.
fn alternates(objects: &Path) -> Result<Vec<PathBuf>> {
    let list = objects.join("info/alternates");
    match list.symlink_metadata() {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new())
        }
        Err(error) => return Err(error).context("inspect an object alternates list"),
    }
    let text =
        read_small_regular(&list, POINTER_LIMIT).context("read an object alternates list")?;
    text.lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            // Git reads a quoted line C-style; refuse rather than misread it.
            anyhow::ensure!(!line.starts_with('"'), "quoted object alternate");
            Ok(objects.join(line))
        })
        .collect()
}

/// The path a one-line Git pointer file names after `prefix`.
fn pointer(file: &Path, prefix: &[u8]) -> Result<PathBuf> {
    let text = read_small_regular(file, POINTER_LIMIT).context("read a Git pointer file")?;
    let target = text
        .as_bytes()
        .strip_prefix(prefix)
        .context("malformed Git pointer file")?
        .trim_ascii_end();
    anyhow::ensure!(!target.is_empty(), "empty Git pointer file");
    Ok(PathBuf::from(OsStr::from_bytes(target)))
}
