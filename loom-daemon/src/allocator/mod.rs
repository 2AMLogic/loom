//! Process-memory attribution from `/proc` and in-process jemalloc counters (#16591).
//!
//! The Linux daemon grew to 11.86 GB of anonymous memory in one PID under glibc
//! malloc. [`procfs`] reads the kernel's per-process figures and classifies
//! anonymous regions for `loom-daemon allocator-probe`, while [`jemalloc`]
//! refreshes jemalloc's `epoch` and reads `stats.allocated`, `stats.active`,
//! `stats.resident`, `stats.retained`, `stats.metadata` and `stats.mapped` in
//! binaries that install `tikv_jemallocator::Jemalloc` as `#[global_allocator]`
//! (`loom-daemon` on Linux, #16587 / #16645).

pub mod glibc;
pub mod jemalloc;
pub mod procfs;

#[cfg(test)]
mod tests;

use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use glibc::GlibcPolicy;

/// Monitor cadence in seconds; `0` disables the periodic `allocator:` log line.
pub const MONITOR_INTERVAL_ENV: &str = "LOOM_DAEMON_ALLOCATOR_MONITOR_SECS";
/// Default cadence of the periodic `allocator:` log line (10 minutes).
pub const DEFAULT_MONITOR_INTERVAL: Duration = Duration::from_secs(600);

/// Fresh in-process jemalloc byte counters read after advancing `epoch` (#16591).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JemallocStats {
    /// jemalloc statistics epoch after the refresh (`epoch` mallctl).
    pub epoch: u64,
    /// `stats.allocated`: live bytes currently held by application allocations.
    pub allocated_bytes: u64,
    /// `stats.active`: bytes in active pages backing live allocations.
    pub active_bytes: u64,
    /// `stats.resident`: maximum bytes in physically resident allocator data pages
    /// (metadata, active pages, and undecayed dirty pages).
    pub resident_bytes: u64,
    /// `stats.retained`: virtual memory bytes retained rather than unmapped (`munmap`);
    /// virtual address space only, not necessarily resident.
    pub retained_bytes: u64,
    /// `stats.metadata`: bytes dedicated to jemalloc internal metadata.
    pub metadata_bytes: u64,
    /// `stats.mapped`: bytes in active extents mapped by jemalloc.
    pub mapped_bytes: u64,
}

static STATS_READER: OnceLock<fn() -> Option<JemallocStats>> = OnceLock::new();

/// Register the process-wide jemalloc counter reader.
///
/// Only binaries whose `#[global_allocator]` is `tikv_jemallocator::Jemalloc`
/// install a reader, so binaries that keep the system allocator (`loom-tools`,
/// library unit tests) report `None` rather than misreporting an idle jemalloc
/// arena as their heap.
pub fn register_jemalloc_stats_reader(reader: fn() -> Option<JemallocStats>) {
    let _ = STATS_READER.set(reader);
}

/// Read fresh in-process jemalloc counters when `Jemalloc` is installed as this
/// binary's global allocator.
#[must_use]
pub fn jemalloc_stats() -> Option<JemallocStats> {
    STATS_READER.get().and_then(|reader| reader())
}

/// Combined `/proc` and in-process jemalloc snapshot for one log tick (#16591).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub pid: u32,
    pub memory: Option<procfs::ProcMemory>,
    /// Resident bytes inside 64 MiB-aligned anonymous reservations — glibc's
    /// thread arenas, which serve the C libraries' allocations.
    pub glibc_heaps: Option<procfs::HeapBreakdown>,
    pub jemalloc: Option<JemallocStats>,
}

impl Snapshot {
    /// Capture `/proc/<pid>/smaps_rollup` and its 64 MiB reservations alongside
    /// fresh in-process jemalloc counters (only paired when `pid` is the
    /// current process).
    #[must_use]
    pub fn capture(pid: u32) -> Self {
        let jemalloc = (pid == std::process::id()).then(jemalloc_stats).flatten();
        Self {
            pid,
            memory: procfs::proc_memory(pid).ok(),
            glibc_heaps: procfs::mappings(pid)
                .ok()
                .map(|m| procfs::heap_breakdown(&m)),
            jemalloc,
        }
    }

    /// Format a single structured `allocator:` line for `daemon.log`.
    #[must_use]
    pub fn log_line(&self, site: &str) -> String {
        fn opt_u64(v: Option<u64>) -> String {
            v.map_or_else(|| "NA".to_owned(), |n| n.to_string())
        }
        let rss_kb = opt_u64(self.memory.map(|m| m.rss_kb));
        let pss_kb = opt_u64(self.memory.and_then(|m| m.pss_kb));
        let anon_kb = opt_u64(self.memory.map(|m| m.anon_kb));
        let vmhwm_kb = opt_u64(self.memory.and_then(|m| m.vm_hwm_kb));
        let threads = opt_u64(self.memory.and_then(|m| m.threads.map(u64::from)));
        let heap_regions = opt_u64(self.glibc_heaps.map(|h| u64::from(h.heap_regions)));
        let heap_rss_kb = opt_u64(self.glibc_heaps.map(|h| h.rss_kb));
        let glibc = glibc::policy().map_or_else(GlibcPolicy::na_fields, |p| p.log_fields());
        let epoch = opt_u64(self.jemalloc.map(|j| j.epoch));
        let allocated = opt_u64(self.jemalloc.map(|j| j.allocated_bytes));
        let active = opt_u64(self.jemalloc.map(|j| j.active_bytes));
        let resident = opt_u64(self.jemalloc.map(|j| j.resident_bytes));
        let retained = opt_u64(self.jemalloc.map(|j| j.retained_bytes));
        let metadata = opt_u64(self.jemalloc.map(|j| j.metadata_bytes));
        let mapped = opt_u64(self.jemalloc.map(|j| j.mapped_bytes));
        format!(
            "allocator: site={site} pid={} rss_kb={rss_kb} pss_kb={pss_kb} anon_kb={anon_kb} \
             vmhwm_kb={vmhwm_kb} threads={threads} heap_regions={heap_regions} \
             heap_rss_kb={heap_rss_kb} {glibc} jemalloc_epoch={epoch} \
             allocated_bytes={allocated} active_bytes={active} resident_bytes={resident} \
             retained_bytes={retained} metadata_bytes={metadata} mapped_bytes={mapped}",
            self.pid
        )
    }
}

/// Parse [`MONITOR_INTERVAL_ENV`]: `None` / invalid -> [`DEFAULT_MONITOR_INTERVAL`],
/// `"0"` -> `None` (disabled), positive integer seconds -> `Some(Duration)`.
#[must_use]
pub fn monitor_interval(raw: Option<&str>) -> Option<Duration> {
    match raw.map(str::trim) {
        None | Some("") => Some(DEFAULT_MONITOR_INTERVAL),
        Some("0") => None,
        Some(text) => match text.parse::<u64>() {
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => Some(DEFAULT_MONITOR_INTERVAL),
        },
    }
}

/// Emit one `allocator:` log line for the current process.
pub fn log_snapshot(site: &str) {
    log::info!("{}", Snapshot::capture(std::process::id()).log_line(site));
}

/// Spawn the periodic `allocator:` log task when `interval` is `Some`.
pub fn spawn_monitor(interval: Option<Duration>) {
    let Some(interval) = interval.filter(|d| !d.is_zero()) else {
        return;
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let _ = tokio::task::spawn_blocking(|| log_snapshot("periodic")).await;
        }
    });
}
