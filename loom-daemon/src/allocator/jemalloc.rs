//! In-process jemalloc `mallctl` counter reader (#16591).
//!
//! Only binaries that install `tikv_jemallocator::Jemalloc` as
//! `#[global_allocator]` (`loom-daemon` on Linux, and the jemalloc integration
//! test binary) call [`install_global_reader`]. Binaries that keep the system
//! allocator (`loom-tools`, library unit tests) leave the reader uninstalled so
//! `jemalloc_stats()` returns `None` instead of reading an unused arena.

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::CStr;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::{Mutex, PoisonError};

    use libc::{c_void, size_t};

    use crate::allocator::{register_jemalloc_stats_reader, JemallocStats};

    /// Serializes `epoch` advance + `stats.*` reads so two concurrent readers
    /// never interleave mid-refresh.
    static REFRESH_LOCK: Mutex<()> = Mutex::new(());

    /// Install the linked `tikv_jemalloc_sys::mallctl` reader as the
    /// process-wide jemalloc stats provider.
    pub fn install_global_reader() {
        register_jemalloc_stats_reader(read_stats);
    }

    fn advance_epoch() -> Option<u64> {
        let mut current: u64 = 0;
        let mut current_len: size_t = size_of::<u64>();
        let advance: u64 = 1;
        // SAFETY: `c"epoch"` is NUL-terminated; `current` (`u64`) and `advance`
        // (`u64`) match jemalloc's `uint64_t` `epoch` CTL contract, and
        // `current_len` carries `size_of::<u64>()` on entry.
        let rc = unsafe {
            tikv_jemalloc_sys::mallctl(
                c"epoch".as_ptr(),
                (&raw mut current).cast::<c_void>(),
                &raw mut current_len,
                (&raw const advance).cast_mut().cast::<c_void>(),
                size_of::<u64>(),
            )
        };
        (rc == 0 && current_len == size_of::<u64>()).then_some(current)
    }

    fn read_size_t(name: &CStr) -> Option<u64> {
        let mut value: size_t = 0;
        let mut value_len: size_t = size_of::<size_t>();
        // SAFETY: `name` is NUL-terminated; `value` (`size_t`) matches the
        // `size_t` type of jemalloc's `stats.*` byte counters, `value_len`
        // carries `size_of::<size_t>()`, and `newp` is null (`newlen == 0`) for
        // a read-only query.
        let rc = unsafe {
            tikv_jemalloc_sys::mallctl(
                name.as_ptr(),
                (&raw mut value).cast::<c_void>(),
                &raw mut value_len,
                ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && value_len == size_of::<size_t>()).then_some(value as u64)
    }

    /// Advance jemalloc's statistics epoch and read a fresh snapshot of its
    /// byte counters. Returns `None` if jemalloc statistics were disabled at
    /// compile time or any required counter fails to read.
    #[must_use]
    pub fn read_stats() -> Option<JemallocStats> {
        let _guard = REFRESH_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let epoch = advance_epoch()?;
        Some(JemallocStats {
            epoch,
            allocated_bytes: read_size_t(c"stats.allocated")?,
            active_bytes: read_size_t(c"stats.active")?,
            resident_bytes: read_size_t(c"stats.resident")?,
            retained_bytes: read_size_t(c"stats.retained")?,
            metadata_bytes: read_size_t(c"stats.metadata")?,
            mapped_bytes: read_size_t(c"stats.mapped")?,
        })
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    /// No-op off Linux, where the daemon binary uses the system allocator.
    pub fn install_global_reader() {}
}

pub use imp::install_global_reader;
