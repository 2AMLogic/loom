//! Directories under `work/` that no clone identity record names (#17848): a
//! session's own checkout, or one with a name no clone can have. The pass
//! never touches one and evaluates the rest of the seat, after it has listed
//! what the directory holds: everything inside it, the checkouts it has
//! registered, the working tree it is configured with, and whatever its Git
//! metadata and symlinks point at elsewhere. Nothing that holds, or sits
//! inside, one of those paths is removed.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use super::{read_small_regular, repository};

/// The kept wording of a checkout or clone an unattributed directory holds.
pub(super) const HELD_REASON: &str = "an unattributed directory contains, owns or depends on it";

/// Bound on each Git pointer file the walk reads.
const POINTER_LIMIT: u64 = 65536;

/// Bound on the symlinks one lookup follows, as the kernel's own.
const LINK_LIMIT: usize = 40;

/// The paths the volume's unattributed directories hold.
#[derive(Default)]
pub(super) struct Holdings {
    held: BTreeSet<PathBuf>,
    /// Symlinks, and directories left again by `..`, that the lookup of a
    /// held path goes through. Removing something that contains one breaks
    /// the lookup; what sits beside it inside them is not held.
    through: BTreeSet<PathBuf>,
    /// The verb's budget ran out during a walk, so the holdings are
    /// incomplete and nothing may be removed on their strength.
    pub(super) cut_short: bool,
}

impl Holdings {
    /// Whether removing `path`, or anything in it, could take something held:
    /// a held path is inside it, it is inside a held path, or the lookup of
    /// a held path goes through it.
    pub(super) fn touches(&self, path: &Path) -> bool {
        self.held
            .iter()
            .any(|held| held.starts_with(path) || path.starts_with(held))
            || self.through.iter().any(|passed| passed.starts_with(path))
    }

    /// Add everything the unattributed directory `dir` holds. An error means
    /// that could not be established, so nothing on the seat may be removed.
    /// `spent` is asked before each directory the walk reads; once it says
    /// so the walk ends and [`Holdings::cut_short`] is set.
    pub(super) fn add(&mut self, dir: &Path, spent: &dyn Fn() -> bool) -> Result<()> {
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
        self.walk(dir, spent)
    }

    /// Find what anything inside `dir` points at elsewhere: a symlink, a
    /// gitfile or `commondir`, borrowed object stores, and the checkouts
    /// registered by it or by any repository nested in it. Symlinks are never
    /// traversed.
    fn walk(&mut self, dir: &Path, spent: &dyn Fn() -> bool) -> Result<()> {
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            if spent() {
                self.cut_short = true;
                break;
            }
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
                    self.hold(path.clone())?;
                    // Git reads an object store's list through a linked
                    // `info`, which the walk does not enter.
                    if entry.file_name() == "info" {
                        for store in alternates(&current)? {
                            self.hold(store)?;
                        }
                    }
                    if entry.file_name() == ".git" {
                        self.configured_worktrees(&path)?;
                    } else if is_config(&entry.file_name())
                        && current.join("HEAD").is_file()
                        && path.is_file()
                    {
                        self.configured_worktree(&current, &path)?;
                    }
                } else if kind.is_dir() {
                    if entry.file_name() == ".git" {
                        // A nested repository's own working tree (a
                        // `core.worktree` is read below, with its config).
                        self.hold(current.clone())?;
                    }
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
                    let gitdir = current.join(pointer(&path, b"gitdir: ")?);
                    self.configured_worktrees(&gitdir)?;
                    self.hold(gitdir)?;
                } else if is_config(&entry.file_name()) && current.join("HEAD").is_file() {
                    // Of any Git directory in here, whatever its layout.
                    self.configured_worktree(&current, &path)?;
                } else if entry.file_name() == "commondir" && current.join("HEAD").is_file() {
                    self.hold(current.join(pointer(&path, b"")?))?;
                }
            }
        }
        Ok(())
    }

    /// The working trees the Git directory `gitdir`, outside the walk's own
    /// reach, is configured with, its own or its common directory's.
    fn configured_worktrees(&mut self, gitdir: &Path) -> Result<()> {
        let common = common_dir(gitdir)?;
        for dir in std::iter::once(gitdir).chain(common.as_deref()) {
            for name in ["config", "config.worktree"] {
                let config = dir.join(name);
                if config.is_file() {
                    self.configured_worktree(dir, &config)?;
                }
            }
        }
        Ok(())
    }

    /// Hold the `core.worktree` that `config`, a file of `gitdir`, names, and
    /// every file Git reads for it, includes among them. A configuration Git
    /// cannot read is an error.
    fn configured_worktree(&mut self, gitdir: &Path, config: &Path) -> Result<()> {
        let file = config
            .to_str()
            .context("non-UTF-8 Git configuration path")?;
        // Each entry is preceded by the file it was read from.
        let listing = repository::git(
            gitdir,
            &[
                "config",
                "--file",
                file,
                "--includes",
                "--show-origin",
                "--name-only",
                "--null",
                "--list",
            ],
        )
        .context("list a repository's configuration files")?;
        let origins: BTreeSet<&str> = listing
            .split('\0')
            .step_by(2)
            .filter_map(|origin| origin.strip_prefix("file:"))
            .collect();
        for origin in origins {
            self.hold(gitdir.join(origin))?;
        }
        let value = repository::git(
            gitdir,
            &[
                "config",
                "--file",
                file,
                "--includes",
                "--type=path",
                "--null",
                "--default=",
                "--get",
                "core.worktree",
            ],
        )
        .context("read a repository's configured working tree")?;
        let value = value.strip_suffix('\0').unwrap_or(&value);
        if !value.is_empty() {
            self.hold(gitdir.join(value))?;
        }
        Ok(())
    }

    /// Hold `path`, under its own name and its resolved one, along with what
    /// its lookup goes through and every object store it borrows from,
    /// directly or through another.
    fn hold(&mut self, path: PathBuf) -> Result<()> {
        let mut pending = vec![path];
        while let Some(path) = pending.pop() {
            if !self.held.insert(path.clone()) {
                continue;
            }
            let Some(resolved) = self.resolve(&path)? else {
                continue;
            };
            // A linked worktree's administration directory reads the objects
            // of its common directory, which need not be held itself.
            if let Some(common) = common_dir(&resolved)? {
                pending.push(common.join("objects"));
            }
            // It may be an object store or a Git directory.
            for objects in [resolved.clone(), resolved.join("objects")] {
                pending.extend(alternates(&objects)?);
            }
            self.held.insert(resolved);
        }
        Ok(())
    }

    /// Follow `path` one component at a time, noting every symlink of every
    /// chain and every directory that `..` leaves. `None` when it leads
    /// nowhere: what the lookup went through is noted all the same.
    fn resolve(&mut self, path: &Path) -> Result<Option<PathBuf>> {
        let mut resolved = PathBuf::new();
        let mut rest: VecDeque<OsString> = parts(path).collect();
        let mut links = 0;
        while let Some(part) = rest.pop_front() {
            if part == ".." {
                self.through.insert(resolved.clone());
                resolved.pop();
                continue;
            }
            resolved.push(&part);
            let metadata = match resolved.symlink_metadata() {
                Ok(metadata) => metadata,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error).context("follow a path it uses"),
            };
            if !metadata.is_symlink() {
                continue;
            }
            self.through.insert(resolved.clone());
            links += 1;
            if links > LINK_LIMIT {
                return Ok(None);
            }
            let target = std::fs::read_link(&resolved).context("read a symlink it uses")?;
            resolved.pop();
            if target.is_absolute() {
                resolved = PathBuf::new();
            }
            for part in parts(&target).collect::<Vec<_>>().into_iter().rev() {
                rest.push_front(part);
            }
        }
        Ok(Some(resolved))
    }
}

fn is_config(name: &OsStr) -> bool {
    name == "config" || name == "config.worktree"
}

/// The common directory the Git directory `gitdir` names, if it names one.
fn common_dir(gitdir: &Path) -> Result<Option<PathBuf>> {
    let file = gitdir.join("commondir");
    if !file.is_file() || !gitdir.join("HEAD").is_file() {
        return Ok(None);
    }
    Ok(Some(gitdir.join(pointer(&file, b"")?)))
}

/// The components of `path`, without the `.` ones.
fn parts(path: &Path) -> impl Iterator<Item = OsString> + '_ {
    path.components()
        .filter(|part| *part != Component::CurDir)
        .map(|part| part.as_os_str().to_os_string())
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
