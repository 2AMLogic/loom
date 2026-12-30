//! Inspect the same mount through directory descriptors. Drop every handle
//! inside a candidate before the host process scan (it sees our FDs too).

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fd::{AsFd, BorrowedFd};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};

use super::super::mount_boundary::{mount_id_at, remove_open_directory, OPEN_DIR};
use crate::session_scratch::{
    read_marker_session, try_restore_quarantined, MARKER, QUARANTINE_PREFIX,
};

pub(super) struct IdleTree {
    directory: Metadata,
    pub bytes: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_noreplace(parent: &File, from: &str, to: &str) -> io::Result<()> {
    Ok(fs::renameat_with(parent, from, parent, to, fs::RenameFlags::NOREPLACE)?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_noreplace(_: &File, _: &str, _: &str) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The directory at `name` whose marker names session `id`.
fn marked_directory(parent: &File, name: &str, id: &str, mount: u64) -> Option<File> {
    let dir = File::from(fs::openat(parent, name, OPEN_DIR, Mode::empty()).ok()?);
    let marker = Path::new(MARKER);
    if mount_id_at(&dir, Path::new(".")).ok()? != mount
        || mount_id_at(&dir, marker).ok()? != mount
        || FileType::from_raw_mode(
            fs::statat(&dir, marker, AtFlags::SYMLINK_NOFOLLOW)
                .ok()?
                .st_mode,
        ) != FileType::RegularFile
    {
        return None;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(fs::openat(&dir, marker, flags, Mode::empty()).ok()?);
    (file.metadata().ok()?.is_file() && read_marker_session(file).as_deref() == Some(id))
        .then_some(dir)
}

impl IdleTree {
    pub(super) fn inspect(parent: &File, id: &str, mount: u64, cutoff: i64) -> Option<Self> {
        let dir = marked_directory(parent, id, id, mount)?;
        let directory = dir.metadata().ok()?;
        let bytes = complete_idle_size(&dir, mount, cutoff)?;
        Some(Self { directory, bytes })
    }

    /// Move the tree out of its issued path, ask `still_unused` about the new
    /// name, then unlink. A user who arrived earlier shows up under that name;
    /// none can arrive later through the old one. Any other outcome puts the
    /// tree back. `Ok(false)` when `still_unused` vetoed.
    pub(super) fn remove(
        &self,
        root: &Path,
        parent: &File,
        id: &str,
        mount: u64,
        cutoff: i64,
        still_unused: &mut dyn FnMut(&str) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let held = format!("{QUARANTINE_PREFIX}{id}");
        self.quarantine(parent, id, &held, mount, cutoff)?;
        // No handle inside the tree is open here: the scan would see it.
        let removed = still_unused(&held).and_then(|unused| {
            if unused {
                self.unlink(parent, id, &held, mount, cutoff)?;
            }
            Ok(unused)
        });
        if !matches!(removed, Ok(true)) {
            // A busy directory is being restored by its returning session.
            try_restore_quarantined(&root.join(id))?;
        }
        removed
    }

    fn quarantine(
        &self,
        parent: &File,
        id: &str,
        held: &str,
        mount: u64,
        cutoff: i64,
    ) -> io::Result<()> {
        let dir = marked_directory(parent, id, id, mount)
            .ok_or_else(|| io::Error::other("ownership or mount changed during scan"))?;
        dir.try_lock().map_err(io::Error::from)?;
        let current = dir.metadata()?;
        let identity =
            |m: &Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec(), m.mtime(), m.mtime_nsec());
        if identity(&current) != identity(&self.directory)
            || complete_idle_size(&dir, mount, cutoff) != Some(self.bytes)
        {
            return Err(io::Error::other("session directory changed during scan"));
        }
        // The allocator holds this while it decides what `id` names.
        parent.try_lock().map_err(io::Error::from)?;
        let renamed = rename_noreplace(parent, id, held);
        parent.unlock()?;
        renamed
    }

    fn unlink(
        &self,
        parent: &File,
        id: &str,
        held: &str,
        mount: u64,
        cutoff: i64,
    ) -> io::Result<()> {
        let dir = marked_directory(parent, held, id, mount)
            .ok_or_else(|| io::Error::other("ownership or mount changed during scan"))?;
        self.unlink_opened(parent, dir, held, mount, cutoff)
    }

    fn unlink_opened(
        &self,
        parent: &File,
        dir: File,
        held: &str,
        mount: u64,
        cutoff: i64,
    ) -> io::Result<()> {
        dir.try_lock().map_err(io::Error::from)?;
        // A returning session may have restored the directory between the open
        // and the lock. Restoring takes this lock, so the answer now holds.
        let named = fs::statat(parent, held, AtFlags::SYMLINK_NOFOLLOW)?;
        let locked = fs::fstat(&dir)?;
        if (named.st_dev, named.st_ino) != (locked.st_dev, locked.st_ino) {
            return Err(io::Error::other("session directory was restored during scan"));
        }
        let current = dir.metadata()?;
        // The rename itself moved this directory's ctime.
        let identity = |m: &Metadata| (m.dev(), m.ino(), m.mtime(), m.mtime_nsec());
        if identity(&current) != identity(&self.directory)
            || complete_idle_size(&dir, mount, cutoff) != Some(self.bytes)
        {
            return Err(io::Error::other("session directory changed during scan"));
        }
        remove_open_directory(parent, Path::new(held), dir, mount, Some(Path::new(MARKER)))
    }
}

fn complete_idle_size(dir: &File, mount: u64, cutoff: i64) -> Option<u64> {
    let mut remaining = super::super::IDLE_WALK_ENTRY_CAP;
    // Bound open descriptors and stack depth even on trees built via openat.
    idle_bytes(dir.as_fd(), cutoff, &mut remaining, 128, &|fd, path| {
        mount_id_at(fd, path).ok() == Some(mount)
    })
}

/// None includes a recent write or inode change (a timestamp-preserving copy
/// leaves only ctime behind), nested mount, exhausted directory budget,
/// and every I/O error. Only a complete idle tree supplies a byte count.
fn idle_bytes(
    dir: BorrowedFd<'_>,
    cutoff: i64,
    remaining: &mut usize,
    depth_left: usize,
    same_mount: &dyn Fn(BorrowedFd<'_>, &Path) -> bool,
) -> Option<u64> {
    *remaining = remaining.checked_sub(1)?;
    if !same_mount(dir, Path::new(".")) || fs::fstat(dir).ok()?.st_mtime >= cutoff {
        return None;
    }
    let mut bytes = 0u64;
    for entry in fs::Dir::read_from(dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().to_bytes();
        if matches!(name, b"." | b"..") {
            continue;
        }
        let name = Path::new(OsStr::from_bytes(name));
        if !same_mount(dir, name) {
            return None;
        }
        let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        // Not asked of `dir` itself: the quarantine rename changes its ctime.
        if stat.st_mtime >= cutoff || stat.st_ctime >= cutoff {
            return None;
        }
        let size = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let child = fs::openat(dir, name, OPEN_DIR, Mode::empty()).ok()?;
            idle_bytes(child.as_fd(), cutoff, remaining, depth_left.checked_sub(1)?, same_mount)?
        } else {
            u64::try_from(stat.st_size).ok()?
        };
        bytes = bytes.saturating_add(size);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_restored_between_open_and_lock_is_not_unlinked() {
        let temp = tempfile::tempdir().unwrap();
        let id = "returning-session";
        let (issued, held) = (temp.path().join(id), format!("{QUARANTINE_PREFIX}{id}"));
        std::fs::create_dir(&issued).unwrap();
        std::fs::write(issued.join(MARKER), format!("session={id}\n")).unwrap();
        std::fs::write(issued.join("payload"), b"keep").unwrap();
        let parent = File::open(temp.path()).unwrap();
        let mount = mount_id_at(&parent, Path::new(".")).unwrap();
        let tree = IdleTree::inspect(&parent, id, mount, i64::MAX).unwrap();
        tree.quarantine(&parent, id, &held, mount, i64::MAX)
            .unwrap();
        let dir = marked_directory(&parent, &held, id, mount).unwrap();
        assert!(try_restore_quarantined(&issued).unwrap().is_none());
        assert!(tree
            .unlink_opened(&parent, dir, &held, mount, i64::MAX)
            .is_err());
        assert_eq!(std::fs::read(issued.join("payload")).unwrap(), b"keep");
        assert!(issued.join(MARKER).is_file());
    }

    #[test]
    fn incomplete_walk_or_nested_mount_is_never_idle() {
        let temp = tempfile::tempdir().unwrap();
        let child = temp.path().join("subtree");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("payload"), b"keep").unwrap();
        let dir = File::open(temp.path()).unwrap();
        let inspect = |mut budget: usize, different: &str| {
            idle_bytes(dir.as_fd(), i64::MAX, &mut budget, 128, &|_, name| {
                name != Path::new(different)
            })
        };
        assert_eq!(inspect(2, ""), Some(4));
        assert_eq!(inspect(1, ""), None);
        assert_eq!(inspect(2, "subtree"), None);
        assert_eq!(inspect(2, "payload"), None, "a bind-mounted file also vetoes removal");
        assert_eq!(std::fs::read(child.join("payload")).unwrap(), b"keep");
    }
}
