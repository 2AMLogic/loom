//! Capacity probes for the worktree-root volume (#3811) and / (#17404).
//!
//! The worktree probes resolve the configured worktree root and walk up to
//! its nearest existing ancestor, matching the shell helper's probe target.
//! The daemon reads native filesystem counters so source and mount names
//! cannot affect measurements. A failed reading is absent (#4164). The disk
//! hygiene passes ([crate::eager_reclaim], [crate::worktree_reaper]), the disk
//! admission floor ([crate::disk_floor], #18036) and the exported loom.host.*
//! disk metrics use these probes.
//!
//! # Why the reclaim predicates read this directly, not `host_status` (#12114)
//!
//! `host_status` publishes an EWMA-filtered `vol_free_bytes` for the
//! worktree-root volume only. Each reclaim predicate below was weighed for a
//! move onto it; none moved, because a smoothed free-space value lags in both
//! directions that matter (a build filling the disk, and the free space a
//! reclaim pass just returned), and free disk space does not spike the way
//! CPU does, so there is no one-sample noise to filter out.
//!
//! | Call site | Outcome | Reason |
//! |---|---|---|
//! | `eager_reclaim.rs` (`free_gb` closure) | kept raw | measures the volume after each reclaim step to decide whether to continue; a lagging filter would not see the space just freed |
//! | `eager_reclaim/idle_schedule.rs` | kept raw | the pressure trigger acts on a falling edge; the filter delays reclaim while a build fills the disk |
//! | `eager_reclaim/level_trigger.rs` | kept raw | same level trigger, and it feeds the edge decision the reclaim pass is run from |
//! | `worktree_reaper.rs` (`report.free_gb`) | kept raw | reports the free space after the pass; must reflect what the pass freed |
//! | `worktree_reaper/artifact_reclaim.rs` (`floor_reached`) | kept raw | stop condition checked between deletions on the artifact's own volume, which need not be the published one |
//! | `deep_clean.rs` | kept raw | measures the primary checkout's volume (`path_free_gb`), which is not the published worktree-root volume |
//! | `docker_image_clean.rs` | kept raw | measures Docker's data root, a volume `host_status` does not publish |
//! | `fetch_headroom.rs` | kept raw | measures the checkout's own volume, not the published one |
//!
//! None of the call sites above gates dispatch (the work finder's disk term was
//! removed in #12406). The one admission use of these probes is the pause
//! below a low hard floor in [`crate::disk_floor`] (#18036), which also reads
//! them raw.

use std::{fs::File, path::Path};

use crate::worktree_root::worktree_root;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DiskSpace {
    available_bytes: Option<u64>,
    total_bytes: Option<u64>,
    /// Blocks only a privileged process may use (ext4's reserved blocks).
    reserved_bytes: u64,
}

impl DiskSpace {
    #[cfg(unix)]
    fn from_blocks(block_size: u64, total: u64, available: u64) -> Self {
        if block_size == 0 {
            return Self::default();
        }
        // The OS can encode a negative f_bavail in this unsigned field once
        // reserved space is in use. Unprivileged processes have zero usable bytes.
        let available = available.cast_signed().max(0).cast_unsigned();
        Self {
            available_bytes: Some(available.saturating_mul(block_size)),
            // An all-ones total is the unknown block-count sentinel.
            total_bytes: (total != u64::MAX).then(|| total.saturating_mul(block_size)),
            reserved_bytes: 0,
        }
    }

    /// Record the reserved blocks: those free but not available to us.
    #[cfg(unix)]
    fn with_reserved(mut self, block_size: u64, free: u64) -> Self {
        if let Some(available) = self.available_bytes {
            self.reserved_bytes = free.saturating_mul(block_size).saturating_sub(available);
        }
        self
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn probe_disk_space(path: &Path, file: Option<&File>) -> DiskSpace {
    let stats = match file {
        Some(file) => rustix::fs::fstatvfs(file),
        None => rustix::fs::statvfs(path),
    };
    stats
        .map(|stats| {
            DiskSpace::from_blocks(stats.f_frsize, stats.f_blocks, stats.f_bavail)
                .with_reserved(stats.f_frsize, stats.f_bfree)
        })
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn probe_disk_space(path: &Path, file: Option<&File>) -> DiskSpace {
    // Darwin's statfs exposes 64-bit block counts. Its statvfs ABI uses
    // 32-bit counters, which cannot represent some large volumes.
    let stats = match file {
        Some(file) => rustix::fs::fstatfs(file),
        None => rustix::fs::statfs(path),
    };
    stats
        .map(|stats| {
            DiskSpace::from_blocks(u64::from(stats.f_bsize), stats.f_blocks, stats.f_bavail)
                .with_reserved(u64::from(stats.f_bsize), stats.f_bfree)
        })
        .unwrap_or_default()
}

#[cfg(not(unix))]
fn probe_disk_space(_path: &Path, _file: Option<&File>) -> DiskSpace {
    DiskSpace::default()
}

/// Walk up to the nearest existing ancestor without creating a directory.
fn nearest_existing_ancestor(path: &Path) -> &Path {
    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(parent) => probe = parent,
            None => break,
        }
    }
    probe
}

/// Whole GiB available on the filesystem hosting the resolved worktree root.
/// Returns None when free space cannot be measured (#4164).
#[must_use]
pub fn worktree_root_free_gb(repo_root: &Path) -> Option<u64> {
    path_free_gb(&worktree_root(repo_root))
}

/// Whole GiB available on the filesystem hosting this path or its nearest
/// existing ancestor (#5919). The value is absent when free space cannot be
/// measured.
#[must_use]
pub fn path_free_gb(path: &Path) -> Option<u64> {
    free_gb(nearest_existing_ancestor(path), None)
}

/// Read capacity from the verified handle when available. A mount or pathname
/// change between verification and measurement must not redirect the probe.
pub(crate) fn free_gb(path: &Path, file: Option<&File>) -> Option<u64> {
    // audited (#16431): the arm only returns the pinned value
    #[cfg(test)]
    #[allow(clippy::significant_drop_in_scrutinee)]
    if let Some(v) = *FREE_GB_OVERRIDE.lock().unwrap() {
        return Some(v);
    }
    probe_disk_space(path, file)
        .available_bytes
        .map(bytes_to_whole_gb)
}

/// Test-only pin for [`path_free_gb`] so tests do not depend on live host disk (#11679).
#[cfg(test)]
static FREE_GB_OVERRIDE: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_free_gb_override(v: Option<u64>) {
    *FREE_GB_OVERRIDE.lock().unwrap() = v;
}

/// The probe path for `/` as seen by the daemon.
const ROOT_PROBE_PATH: &str = "/";

struct DiskObservation {
    space: DiskSpace,
    device: Option<u64>,
}

#[cfg(unix)]
fn open_probe_path(path: &Path) -> rustix::io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};

    // Obtain a metadata handle without requiring permission to read the contents.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = OFlags::PATH;
    #[cfg(target_os = "macos")]
    let flags = OFlags::from_bits_retain(libc::O_EVTONLY.cast_unsigned());
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    let flags = OFlags::RDONLY | OFlags::NONBLOCK;

    open(path, flags | OFlags::CLOEXEC, Mode::empty()).map(File::from)
}

#[cfg(unix)]
fn observe_disk(
    path: &Path,
    open: impl FnOnce(&Path) -> rustix::io::Result<File>,
) -> DiskObservation {
    use std::os::unix::fs::MetadataExt;

    // Both reads use the same handle even if the pathname is replaced in between.
    // If opening fails, a path-only capacity reading can still succeed.
    let file = open(path).ok();
    let device = file
        .as_ref()
        .and_then(|file| file.metadata().ok())
        .map(|meta| meta.dev());
    DiskObservation {
        space: probe_disk_space(path, file.as_ref()),
        device,
    }
}

#[cfg(unix)]
fn probe_host_disk(path: &Path) -> DiskObservation {
    observe_disk(path, open_probe_path)
}

#[cfg(not(unix))]
fn probe_host_disk(path: &Path) -> DiskObservation {
    DiskObservation {
        space: probe_disk_space(path, None),
        device: None,
    }
}

/// Capacity readings for the worktree-root volume and `/`, plus whether the
/// two resolved probe paths are the same filesystem. Every field is
/// independent: `None` means unmeasurable, never zero (#4164).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostDiskSample {
    pub worktree_free: Option<u64>,
    pub worktree_total: Option<u64>,
    pub root_free: Option<u64>,
    pub root_total: Option<u64>,
    pub root_shared_with_worktree: Option<bool>,
}

/// Probe each path independently. Only the relationship gauge uses device IDs.
fn resolve_host_disks(
    worktree_probe: &Path,
    root_probe: &Path,
    probe: impl Fn(&Path) -> DiskObservation,
) -> HostDiskSample {
    let worktree = probe(worktree_probe);
    let root = probe(root_probe);
    HostDiskSample {
        worktree_free: worktree.space.available_bytes,
        worktree_total: worktree.space.total_bytes,
        root_free: root.space.available_bytes,
        root_total: root.space.total_bytes,
        root_shared_with_worktree: worktree.device.zip(root.device).map(|(a, b)| a == b),
    }
}

/// Sample the worktree-root volume and `/` for the host-resource gauges
/// (#17404): `/` can fill up while the worktree volume still looks healthy.
#[must_use]
pub fn sample_host_disks(repo_root: &Path) -> HostDiskSample {
    let wt_root = worktree_root(repo_root);
    resolve_host_disks(
        nearest_existing_ancestor(&wt_root),
        Path::new(ROOT_PROBE_PATH),
        probe_host_disk,
    )
}

/// One volume's capacity as the disk admission floor reads it (#18036).
/// Every field is independent: `None` means unmeasurable, never zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Capacity {
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    /// The filesystem's device ID, to judge two paths on one volume once.
    pub device: Option<u64>,
    /// Mounted read-only: nothing can be written there, so it cannot run out.
    pub read_only: bool,
    /// The most `free_bytes` could ever reach: the total less the reserved
    /// blocks.
    pub usable_bytes: Option<u64>,
}

#[cfg(unix)]
fn is_read_only(path: &Path) -> bool {
    rustix::fs::statvfs(path)
        .is_ok_and(|stats| stats.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
}

#[cfg(not(unix))]
fn is_read_only(_path: &Path) -> bool {
    false
}

/// Capacity of the filesystem hosting `path` or its nearest existing ancestor.
#[must_use]
pub(crate) fn probe_capacity(path: &Path) -> Capacity {
    let probe = nearest_existing_ancestor(path);
    let observation = probe_host_disk(probe);
    Capacity {
        free_bytes: observation.space.available_bytes,
        total_bytes: observation.space.total_bytes,
        usable_bytes: observation
            .space
            .total_bytes
            .map(|total| total.saturating_sub(observation.space.reserved_bytes)),
        device: observation.device,
        read_only: is_read_only(probe),
    }
}

/// Whole GiB (integer floor) from a byte count (#8857).
#[must_use]
pub fn bytes_to_whole_gb(bytes: u64) -> u64 {
    bytes / (1024 * 1024 * 1024)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::env_test_support::EnvGuard;
    use serial_test::serial;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn native_blocks_use_the_fragment_size_and_preserve_zero() {
        let space = DiskSpace::from_blocks(512, 1_048_576, 0);
        assert_eq!(space.available_bytes, Some(0));
        assert_eq!(space.total_bytes, Some(536_870_912));
        assert_eq!(space.available_bytes.map(bytes_to_whole_gb), Some(0));

        let space = DiskSpace::from_blocks(4096, 640_000, 393_216);
        assert_eq!(space.available_bytes, Some(1_610_612_736));
        assert_eq!(space.available_bytes.map(bytes_to_whole_gb), Some(1));
    }

    #[test]
    fn native_blocks_clamp_signed_availability_before_scaling() {
        for available in [0, (-1_i64).cast_unsigned(), (-50_i64).cast_unsigned()] {
            let space = DiskSpace::from_blocks(4096, 1_000, available);
            assert_eq!(space.available_bytes, Some(0));
            assert_eq!(space.total_bytes, Some(4_096_000));
        }
    }

    #[test]
    fn native_blocks_omit_unmeasurable_sizes() {
        assert_eq!(DiskSpace::from_blocks(0, 900, 100), DiskSpace::default());
        let space = DiskSpace::from_blocks(512, u64::MAX, 100);
        assert_eq!(space.available_bytes, Some(51_200));
        assert_eq!(space.total_bytes, None);
    }

    #[test]
    fn test_nearest_existing_ancestor_walks_up() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp.path().join("does/not/exist/yet");
        // Walks up to the tempdir, which exists.
        assert_eq!(nearest_existing_ancestor(&deep), tmp.path());
    }

    #[test]
    fn test_nearest_existing_ancestor_returns_self_when_exists() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(nearest_existing_ancestor(tmp.path()), tmp.path());
    }

    #[test]
    #[serial]
    fn live_worktree_probes_are_independent_of_df_mount_names() {
        let tmp = tempfile::tempdir().unwrap();
        let mount = tmp.path().join("Build Cache 100% - Archive");
        std::fs::create_dir(&mount).unwrap();
        let stub = tmp.path().join("df");
        // The reviewed df reader dropped both counts when it saw this row.
        std::fs::write(
            &stub,
            r#"#!/bin/sh
case "$2" in
    *'Build Cache 100% - Archive'*)
        printf '%s\n' 'Filesystem 1024-blocks Used Available Capacity Mounted on' \
            'tmpfs 524288 524288 0 100% /media/Build Cache 100% - Archive'
        ;;
    *) exec /bin/df "$@" ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(tmp.path().to_path_buf()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        let _env = EnvGuard::set("LOOM_WORKTREE_ROOT", &mount).and_set("PATH", Some(&path));

        let sample = sample_host_disks(tmp.path());
        let free = sample.worktree_free.expect("worktree available bytes");
        assert!(free <= sample.worktree_total.expect("worktree total bytes"));
        assert!(worktree_root_free_gb(tmp.path()).is_some());
    }

    #[test]
    fn floor_capacity_reads_a_writable_volume_through_a_missing_leaf() {
        let tmp = tempfile::tempdir().unwrap();
        let here = probe_capacity(tmp.path());
        let missing = probe_capacity(&tmp.path().join("not/yet"));
        assert!(here.free_bytes.is_some() && here.total_bytes.is_some());
        assert!(!here.read_only);
        assert_eq!(missing.device, here.device);
    }

    #[test]
    fn missing_probe_path_is_unmeasurable() {
        let tmp = tempfile::tempdir().unwrap();
        let observation = probe_host_disk(&tmp.path().join("absent"));
        assert_eq!(observation.space, DiskSpace::default());
        assert_eq!(observation.device, None);
    }

    #[test]
    fn failed_open_can_still_report_capacity_without_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let observation = observe_disk(tmp.path(), |_| Err(rustix::io::Errno::ACCESS));
        assert!(observation.space.available_bytes.is_some());
        assert!(observation.space.total_bytes.is_some());
        assert_eq!(observation.device, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retargeted_worktree_symlink_keeps_identity_and_capacity_together() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let proc = Path::new("/proc");
        let low = probe_host_disk(proc);
        let local = probe_host_disk(tmp.path());
        assert_eq!(low.space.available_bytes, Some(0));
        assert_ne!(low.space.total_bytes, local.space.total_bytes);
        assert_ne!(low.device.unwrap(), local.device.unwrap());

        let worktree = tmp.path().join("worktree");
        let replacement = tmp.path().join("replacement");
        symlink(proc, &worktree).unwrap();
        symlink(tmp.path(), &replacement).unwrap();

        let sample = resolve_host_disks(&worktree, tmp.path(), |path| {
            if path == worktree {
                observe_disk(path, |path| {
                    let file = open_probe_path(path)?;
                    std::fs::rename(&replacement, path).unwrap();
                    Ok(file)
                })
            } else {
                probe_host_disk(path)
            }
        });
        assert_eq!(sample.worktree_free, Some(0));
        assert_eq!(sample.worktree_total, low.space.total_bytes);
        assert_eq!(sample.root_total, local.space.total_bytes);
        assert_eq!(sample.root_shared_with_worktree, Some(false));

        let next = resolve_host_disks(&worktree, tmp.path(), probe_host_disk);
        assert_eq!(next.worktree_total, local.space.total_bytes);
        assert_eq!(next.root_shared_with_worktree, Some(true));
    }

    const WORKTREE_PATH: &str = "/media/Build Cache 100% - Archive";

    fn kb(k: u64) -> u64 {
        k * 1024
    }

    fn space(total_blocks: u64, available_blocks: u64) -> DiskSpace {
        DiskSpace::from_blocks(1024, total_blocks, available_blocks)
    }

    fn resolve(
        worktree: DiskSpace,
        root: DiskSpace,
        worktree_id: Option<u64>,
        root_id: Option<u64>,
    ) -> HostDiskSample {
        resolve_host_disks(Path::new(WORKTREE_PATH), Path::new(ROOT_PROBE_PATH), |path| {
            if path == Path::new(WORKTREE_PATH) {
                DiskObservation {
                    space: worktree,
                    device: worktree_id,
                }
            } else {
                assert_eq!(path, Path::new(ROOT_PROBE_PATH));
                DiskObservation {
                    space: root,
                    device: root_id,
                }
            }
        })
    }

    #[test]
    fn test_root_full_while_worktree_volume_is_healthy() {
        let sample = resolve(space(5_000, 4_000), space(1_000, 0), Some(20), Some(10));
        assert_eq!(sample.worktree_free, Some(kb(4000)));
        assert_eq!(sample.worktree_total, Some(kb(5000)));
        assert_eq!(sample.root_free, Some(0));
        assert_eq!(sample.root_total, Some(kb(1000)));
        assert_eq!(sample.root_shared_with_worktree, Some(false));
    }

    #[test]
    fn full_worktree_with_capacity_like_mount_name_keeps_its_readings() {
        let sample = resolve(space(524_288, 0), space(1_000, 800), Some(20), Some(10));
        assert_eq!(sample.worktree_free, Some(0));
        assert_eq!(sample.worktree_total, Some(536_870_912));
        assert_eq!(sample.worktree_free.map(bytes_to_whole_gb), Some(0));
        assert_eq!(sample.root_free, Some(kb(800)));
        assert_eq!(sample.root_total, Some(kb(1000)));
        assert_eq!(sample.root_shared_with_worktree, Some(false));
    }

    #[test]
    fn test_shared_filesystem_keeps_each_paths_reading() {
        // Space on one filesystem can change between the two filesystem probes.
        let sample = resolve(space(1_000, 800), space(1_000, 799), Some(7), Some(7));
        assert_eq!((sample.worktree_free, sample.worktree_total), (Some(kb(800)), Some(kb(1000))));
        assert_eq!((sample.root_free, sample.root_total), (Some(kb(799)), Some(kb(1000))));
        assert_eq!(sample.root_shared_with_worktree, Some(true));
    }

    #[test]
    fn test_distinct_filesystems_with_equal_capacity_are_not_shared() {
        let equal = space(4_096, 2_048);
        let sample = resolve(equal, equal, Some(42), Some(43));
        assert_eq!(sample.root_free, Some(kb(2048)));
        assert_eq!(sample.root_total, Some(kb(4096)));
        assert_eq!(sample.root_shared_with_worktree, Some(false));
    }

    #[test]
    fn test_a_failed_root_probe_leaves_the_worktree_readings_intact() {
        for (root_id, shared) in [(10, false), (20, true)] {
            let sample =
                resolve(space(5_000, 4_000), DiskSpace::default(), Some(20), Some(root_id));
            assert_eq!((sample.root_free, sample.root_total), (None, None));
            assert_eq!(sample.worktree_free, Some(kb(4000)));
            assert_eq!(sample.worktree_total, Some(kb(5000)));
            assert_eq!(sample.root_shared_with_worktree, Some(shared));
        }
    }

    #[test]
    fn test_a_failed_worktree_probe_leaves_the_root_readings_intact() {
        for (root_id, shared) in [(10, false), (20, true)] {
            let sample = resolve(DiskSpace::default(), space(1_000, 800), Some(20), Some(root_id));
            assert_eq!((sample.worktree_free, sample.worktree_total), (None, None));
            assert_eq!(sample.root_free, Some(kb(800)));
            assert_eq!(sample.root_total, Some(kb(1000)));
            assert_eq!(sample.root_shared_with_worktree, Some(shared));
        }
    }

    #[test]
    fn test_an_unreadable_filesystem_identity_leaves_the_relationship_unknown() {
        for (worktree_id, root_id) in [(None, Some(10)), (Some(20), None), (None, None)] {
            let sample = resolve(space(5_000, 4_000), space(1_000, 800), worktree_id, root_id);
            assert_eq!(sample.root_shared_with_worktree, None);
            assert_eq!(sample.worktree_free, Some(kb(4000)));
            assert_eq!(sample.root_free, Some(kb(800)));
        }
    }

    #[test]
    fn test_each_probe_recovers_on_the_next_successful_tick() {
        let failing_root = resolve(space(5_000, 4_000), DiskSpace::default(), Some(20), Some(10));
        let recovered_root = resolve(space(5_000, 4_000), space(1_000, 0), Some(20), Some(10));
        assert_eq!(failing_root.root_free, None);
        assert_eq!(recovered_root.root_free, Some(0));

        let failing_worktree = resolve(DiskSpace::default(), space(1_000, 800), Some(20), Some(10));
        let recovered_worktree = resolve(space(524_288, 0), space(1_000, 800), Some(20), Some(10));
        assert_eq!(failing_worktree.worktree_free, None);
        assert_eq!(recovered_worktree.worktree_free, Some(0));

        let unknown_then_shared = resolve(space(5_000, 4_000), space(1_000, 800), None, Some(20));
        assert_eq!(unknown_then_shared.root_shared_with_worktree, None);
    }

    #[test]
    #[serial]
    fn test_sample_host_disks_measures_root_on_the_live_host() {
        let tmp = tempfile::tempdir().unwrap();
        let sample = sample_host_disks(tmp.path());
        let root_free = sample
            .root_free
            .expect("the root filesystem must report available bytes");
        assert!(root_free <= sample.root_total.unwrap());
        let worktree_free = sample
            .worktree_free
            .expect("the native probe must measure the worktree");
        assert!(worktree_free <= sample.worktree_total.unwrap());
        assert!(sample.root_shared_with_worktree.is_some());
    }
}
