//! glibc malloc policy for the C libraries linked into the Linux daemon (#16591).
//!
//! `#[global_allocator] = tikv_jemallocator::Jemalloc` moves Rust allocations
//! off glibc malloc (#16645), but the C libraries the binary bundles —
//! `libsqlite3-sys`, `zstd-sys`, `aws-lc-sys` and `ring` — still allocate
//! through glibc, and glibc gives every concurrently allocating thread its own
//! arena: a 64 MiB reservation grown with `mprotect` that, once glibc's dynamic
//! mmap and trim thresholds have ratcheted upward, never gives memory back.
//! Pass 3 of #16591 measured those arenas as the residual anonymous growth of
//! the v0.20.84 daemon while jemalloc's live bytes stayed flat.
//!
//! [`pin_c_library_arenas`] restores the bounds glibc documents as its
//! defaults: setting the mmap and trim thresholds explicitly disables their
//! dynamic adjustment, and the arena cap replaces the default of eight per
//! core. Rust allocations never reach this path, so the policy only shapes the
//! C libraries' footprint. Call it before any thread allocates: arenas that
//! already exist are not destroyed.

use std::sync::OnceLock;

/// The glibc malloc policy in force, as applied by [`pin_c_library_arenas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlibcPolicy {
    /// `M_ARENA_MAX`: arenas glibc may open for the whole process.
    pub arena_max: i32,
    /// `M_TRIM_THRESHOLD`: free bytes at a heap's top that get trimmed.
    pub trim_threshold_bytes: i32,
    /// `M_MMAP_THRESHOLD`: the least allocation size served by a private
    /// mapping, which is returned to the kernel on free.
    pub mmap_threshold_bytes: i32,
}

impl GlibcPolicy {
    /// The `allocator:` log line's `glibc_*` fields for this policy.
    #[must_use]
    pub fn log_fields(&self) -> String {
        format!(
            "glibc_arena_max={} glibc_trim_threshold_bytes={} glibc_mmap_threshold_bytes={}",
            self.arena_max, self.trim_threshold_bytes, self.mmap_threshold_bytes
        )
    }

    /// The same fields as logged when no policy is in force.
    #[must_use]
    pub fn na_fields() -> String {
        "glibc_arena_max=NA glibc_trim_threshold_bytes=NA glibc_mmap_threshold_bytes=NA".to_owned()
    }
}

/// Arenas for the C libraries' allocations; glibc's default is 8 per core.
pub const C_LIBRARY_ARENA_MAX: i32 = 4;
/// glibc's compile-time default for both thresholds, which the dynamic mmap
/// threshold otherwise moves upward to as much as 32 MiB.
pub const DEFAULT_THRESHOLD_BYTES: i32 = 128 * 1024;

static POLICY: OnceLock<Option<GlibcPolicy>> = OnceLock::new();

/// The policy [`pin_c_library_arenas`] applied, once it has run.
#[must_use]
pub fn policy() -> Option<GlibcPolicy> {
    POLICY.get().copied().flatten()
}

/// Cap glibc's arenas and pin its thresholds for this process. Idempotent;
/// `None` when glibc rejected a value (or off Linux), and that `None` is what
/// [`policy`] then reports.
pub fn pin_c_library_arenas() -> Option<GlibcPolicy> {
    *POLICY.get_or_init(apply)
}

#[cfg(target_os = "linux")]
fn apply() -> Option<GlibcPolicy> {
    // SAFETY: `mallopt` only writes glibc malloc's own tunables; glibc
    // documents setting all three before the first multithreaded allocation,
    // which is where the daemon calls it.
    let applied = unsafe {
        libc::mallopt(libc::M_ARENA_MAX, C_LIBRARY_ARENA_MAX) == 1
            && libc::mallopt(libc::M_TRIM_THRESHOLD, DEFAULT_THRESHOLD_BYTES) == 1
            && libc::mallopt(libc::M_MMAP_THRESHOLD, DEFAULT_THRESHOLD_BYTES) == 1
    };
    applied.then_some(GlibcPolicy {
        arena_max: C_LIBRARY_ARENA_MAX,
        trim_threshold_bytes: DEFAULT_THRESHOLD_BYTES,
        mmap_threshold_bytes: DEFAULT_THRESHOLD_BYTES,
    })
}

#[cfg(not(target_os = "linux"))]
fn apply() -> Option<GlibcPolicy> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn policy_fields_name_every_mallopt_value() {
        let policy = GlibcPolicy {
            arena_max: 4,
            trim_threshold_bytes: 131_072,
            mmap_threshold_bytes: 131_072,
        };
        assert_eq!(
            policy.log_fields(),
            "glibc_arena_max=4 glibc_trim_threshold_bytes=131072 glibc_mmap_threshold_bytes=131072"
        );
    }
}
