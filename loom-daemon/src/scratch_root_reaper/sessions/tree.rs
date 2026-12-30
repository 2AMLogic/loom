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
use crate::session_scratch::{read_marker_session, MARKER};

pub(super) struct IdleTree {
    directory: Metadata,
    pub bytes: u64,
}

fn marked_directory(parent: &File, id: &str, mount: u64) -> Option<File> {
    let dir = File::from(fs::openat(parent, id, OPEN_DIR, Mode::empty()).ok()?);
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
        let dir = marked_directory(parent, id, mount)?;
        let directory = dir.metadata().ok()?;
        let bytes = complete_idle_size(&dir, mount, cutoff)?;
        Some(Self { directory, bytes })
    }

    pub(super) fn remove(
        &self,
        parent: &File,
        id: &str,
        mount: u64,
        cutoff: i64,
    ) -> io::Result<()> {
        let dir = marked_directory(parent, id, mount)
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
        remove_open_directory(parent, Path::new(id), dir, mount, Some(Path::new(MARKER)))
    }
}

fn complete_idle_size(dir: &File, mount: u64, cutoff: i64) -> Option<u64> {
    let mut remaining = super::super::IDLE_WALK_ENTRY_CAP;
    // Bound open descriptors and stack depth even on trees built via openat.
    idle_bytes(dir.as_fd(), cutoff, &mut remaining, 128, &|fd, path| {
        mount_id_at(fd, path).ok() == Some(mount)
    })
}

/// None includes a recent write, nested mount, exhausted directory budget,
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
        if stat.st_mtime >= cutoff {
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
