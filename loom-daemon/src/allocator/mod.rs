//! Process-memory attribution and the glibc arena policy (#16591).
//!
//! The Linux daemon grew to 11.86 GB of anonymous memory in one PID. The
//! October report (`docs/notes/ci-telemetry-memory-attribution-11114.md`)
//! could only sample RSS from outside and had to infer the allocator's share.
//! This module gives the daemon the two things that investigation lacked:
//!
//! * **Allocator counters.** glibc's `malloc_info(3)` reports, per process,
//!   the bytes it holds from the OS (`system`), the bytes sitting in free
//!   chunks (`fast` + `rest`, the latter including the top chunk) and the
//!   bytes in directly mmapped chunks. The difference `system - free` is the
//!   **live** heap, which no `/proc` file exposes. Read next to
//!   `/proc/self/smaps_rollup` and the per-region breakdown in [`procfs`], one
//!   log line separates a growing live heap from resident pages the allocator
//!   merely keeps ([`Snapshot::log_line`]).
//! * **A pinned threshold.** By default glibc raises its mmap threshold to the
//!   size of the largest mmapped chunk it ever freed (up to 32 MiB) and its
//!   trim threshold to twice that. After one large transcript or diff is read
//!   and dropped, every later allocation under that size is served from a
//!   thread arena instead of a private mapping, and an arena returns memory
//!   to the OS only when its free top exceeds the raised trim threshold —
//!   which, inside a 64 MiB heap, it never does. [`pin_glibc_thresholds`]
//!   restores both defaults and switches the dynamic adjustment off.
//!
//! Both are glibc-only (`linux-gnu`); on every other target the snapshot
//! carries the `/proc` figures alone and the pin is reported unsupported.

pub mod procfs;

#[cfg(test)]
mod tests;

use std::time::Duration;

/// `0` disables the glibc threshold pin (env > default).
pub const PIN_ENV: &str = "LOOM_DAEMON_MALLOC_PIN";
/// Monitor cadence in seconds; `0` disables the periodic monitor.
pub const MONITOR_INTERVAL_ENV: &str = "LOOM_DAEMON_ALLOCATOR_MONITOR_SECS";
/// Default cadence of the periodic monitor line.
pub const DEFAULT_MONITOR_INTERVAL: Duration = Duration::from_secs(600);
/// glibc `DEFAULT_MMAP_THRESHOLD`: the value its dynamic adjustment moves.
pub const DEFAULT_MMAP_THRESHOLD_BYTES: i32 = 128 * 1024;
/// glibc `DEFAULT_TRIM_THRESHOLD`: likewise.
pub const DEFAULT_TRIM_THRESHOLD_BYTES: i32 = 128 * 1024;

/// Process-wide glibc totals, the block `malloc_info(3)` prints after the
/// last `<heap>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    /// The main arena plus every thread arena.
    pub arenas: u32,
    /// Bytes obtained from the OS for arena chunks (`system current`).
    pub system_bytes: u64,
    /// The high-water mark of `system_bytes` (`system max`).
    pub max_system_bytes: u64,
    /// Bytes in fastbin chunks, zero when glibc omits this total.
    pub fast_bytes: u64,
    /// Bytes in bin chunks, including the top chunk.
    pub rest_bytes: u64,
    /// Directly mmapped chunks.
    pub mmap_count: u64,
    /// Bytes in directly mmapped chunks.
    pub mmap_bytes: u64,
}

impl Totals {
    /// Bytes in chunks handed to the program. A per-thread cache holds up to
    /// 64 bins x 7 chunks of at most 1032 bytes each and still marks them
    /// in use, so this overcounts by at most about 469 KiB per live thread.
    #[must_use]
    pub fn in_use_bytes(&self) -> u64 {
        self.system_bytes
            .saturating_sub(self.fast_bytes)
            .saturating_sub(self.rest_bytes)
    }

    /// Bytes in free chunks, including each arena's top chunk.
    #[must_use]
    pub fn free_bytes(&self) -> u64 {
        self.fast_bytes.saturating_add(self.rest_bytes)
    }
}

/// Parse the process-level block of a `malloc_info(3)` document. Returns
/// `None` if there is no closed heap or a required counter cannot be read.
#[must_use]
pub fn parse_malloc_info(xml: &str) -> Option<Totals> {
    let after_heaps = xml.rsplit_once("</heap>")?.1;
    let arenas = xml.lines().filter(|l| l.starts_with("<heap nr=")).count();
    let attribute = |line: &str, name: &str| -> Option<u64> {
        line.split_once(&format!("{name}=\""))?
            .1
            .split('"')
            .next()
            .and_then(|v| v.parse().ok())
    };
    let entry = |element: &str, kind: &str| {
        let prefix = format!("<{element} type=\"{kind}\"");
        after_heaps
            .lines()
            .map(str::trim_start)
            .find(|line| line.starts_with(&prefix))
    };
    let mmap = entry("total", "mmap")?;
    Some(Totals {
        arenas: u32::try_from(arenas).ok()?,
        system_bytes: attribute(entry("system", "current")?, "size")?,
        max_system_bytes: attribute(entry("system", "max")?, "size")?,
        // glibc 2.43 no longer has fastbins and omits the entire entry.
        fast_bytes: match entry("total", "fast") {
            Some(fast) => attribute(fast, "size")?,
            None => 0,
        },
        rest_bytes: attribute(entry("total", "rest")?, "size")?,
        mmap_count: attribute(mmap, "count")?,
        mmap_bytes: attribute(mmap, "size")?,
    })
}

/// glibc's `malloc_info(3)` document for this process, or `None` off glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn malloc_info_xml() -> Option<String> {
    use std::ffi::CStr;
    let mut buf: *mut libc::c_char = std::ptr::null_mut();
    let mut len: libc::size_t = 0;
    // SAFETY: `open_memstream` writes a heap buffer and its length; both
    // out-pointers are valid for the call and the buffer is freed below.
    let stream = unsafe { libc::open_memstream(&mut buf, &mut len) };
    if stream.is_null() {
        return None;
    }
    // SAFETY: the stream comes from `open_memstream`; options 0 is the only
    // defined value.
    let rc = unsafe { libc::malloc_info(0, stream) };
    // SAFETY: closing the stream flushes it and NUL-terminates the buffer.
    let closed = unsafe { libc::fclose(stream) };
    if rc != 0 || closed != 0 || buf.is_null() {
        // SAFETY: the buffer was allocated by `open_memstream`'s libc.
        unsafe { libc::free(buf.cast()) };
        return None;
    }
    // SAFETY: `fclose` NUL-terminated the buffer; it is freed right after the
    // copy.
    let xml = unsafe { CStr::from_ptr(buf) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: as above.
    unsafe { libc::free(buf.cast()) };
    Some(xml)
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn malloc_info_xml() -> Option<String> {
    None
}

/// The glibc version this process runs against, for the startup log line.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[must_use]
pub fn libc_version() -> String {
    // SAFETY: `gnu_get_libc_version` returns a static NUL-terminated string.
    unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[must_use]
pub fn libc_version() -> String {
    "non-glibc".to_owned()
}

/// One process's memory, from the kernel's and the allocator's points of view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub rss_kb: u64,
    pub anon_kb: u64,
    pub threads: Option<u32>,
    /// `None` for another process than this one, or off glibc.
    pub totals: Option<Totals>,
    /// `None` when `/proc/<pid>/smaps` could not be read.
    pub heaps: Option<procfs::HeapBreakdown>,
}

/// Sample process `pid`. The allocator counters exist only for this process.
#[must_use]
pub fn snapshot(pid: u32) -> Snapshot {
    let memory = procfs::proc_memory(pid).unwrap_or(procfs::ProcMemory {
        rss_kb: 0,
        pss_kb: None,
        anon_kb: 0,
        vm_hwm_kb: None,
        threads: None,
    });
    let totals = if pid == std::process::id() {
        malloc_info_xml().and_then(|xml| parse_malloc_info(&xml))
    } else {
        None
    };
    let heaps = procfs::mappings(pid)
        .ok()
        .map(|m| procfs::heap_breakdown(&m));
    Snapshot {
        rss_kb: memory.rss_kb,
        anon_kb: memory.anon_kb,
        threads: memory.threads,
        totals,
        heaps,
    }
}

impl Snapshot {
    /// Resident bytes inside glibc heaps that do not hold live chunks: the
    /// allocator's retained share. `None` without both the counters and the
    /// region breakdown.
    #[must_use]
    pub fn retained_kb(&self) -> Option<u64> {
        let (totals, heaps) = (self.totals?, self.heaps?);
        let resident = heaps.rss_kb.saturating_add(heaps.main_heap_rss_kb);
        Some(resident.saturating_sub(totals.in_use_bytes() / 1024))
    }

    /// The one-line record: `allocator: site=<site> key=value ...`. Fields
    /// the platform cannot supply are `NA`.
    #[must_use]
    pub fn log_line(&self, site: &str) -> String {
        let na = |v: Option<String>| v.unwrap_or_else(|| "NA".to_owned());
        let totals = self.totals;
        let heaps = self.heaps;
        format!(
            "allocator: site={site} rss_kb={} anon_kb={} threads={} arenas={} in_use_kb={} free_kb={} \
             system_kb={} mmap_kb={} retained_kb={} heap_regions={} full_regions={} heap_committed_kb={} \
             heap_rss_kb={} main_heap_rss_kb={} other_anon_rss_kb={}",
            self.rss_kb,
            self.anon_kb,
            na(self.threads.map(|t| t.to_string())),
            na(totals.map(|t| t.arenas.to_string())),
            na(totals.map(|t| (t.in_use_bytes() / 1024).to_string())),
            na(totals.map(|t| (t.free_bytes() / 1024).to_string())),
            na(totals.map(|t| (t.system_bytes / 1024).to_string())),
            na(totals.map(|t| (t.mmap_bytes / 1024).to_string())),
            na(self.retained_kb().map(|k| k.to_string())),
            na(heaps.map(|h| h.heap_regions.to_string())),
            na(heaps.map(|h| h.full_regions.to_string())),
            na(heaps.map(|h| h.committed_kb.to_string())),
            na(heaps.map(|h| h.rss_kb.to_string())),
            na(heaps.map(|h| h.main_heap_rss_kb.to_string())),
            na(heaps.map(|h| h.other_anon_rss_kb.to_string())),
        )
    }
}

/// Whether the glibc threshold pin is on for an env value (`0`, `false`, `off`
/// and `no` disable it; anything else, including unset, leaves it on).
#[must_use]
pub fn pin_enabled(env_value: Option<&str>) -> bool {
    !matches!(
        env_value
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Pin glibc's mmap and trim thresholds at their defaults, which also switches
/// off the dynamic adjustment (see the module docs).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn pin_glibc_thresholds() -> bool {
    // SAFETY: `mallopt` only inspects its two integers.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, DEFAULT_MMAP_THRESHOLD_BYTES) == 1
            && libc::mallopt(libc::M_TRIM_THRESHOLD, DEFAULT_TRIM_THRESHOLD_BYTES) == 1
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn pin_glibc_thresholds() -> bool {
    false
}

/// Release every whole free page glibc keeps inside its heaps (`malloc_trim`).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn trim_glibc() -> bool {
    // SAFETY: `malloc_trim` is MT-safe; the pad of 0 releases what it can.
    unsafe { libc::malloc_trim(0) == 1 }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim_glibc() -> bool {
    false
}

/// Apply the startup policy and log it with a first snapshot: what was pinned
/// (or why not), against which libc, and where memory stood at the start. A
/// no-op off Linux, where neither `/proc` nor the pin exists.
#[cfg(target_os = "linux")]
pub fn configure() {
    let pin = pin_enabled(std::env::var(PIN_ENV).ok().as_deref());
    let applied = pin && pin_glibc_thresholds();
    let policy = if !pin {
        "default (dynamic) thresholds".to_owned()
    } else if applied {
        format!(
            "pinned mmap_threshold={} trim_threshold={}",
            DEFAULT_MMAP_THRESHOLD_BYTES, DEFAULT_TRIM_THRESHOLD_BYTES
        )
    } else {
        "pin requested but mallopt refused it".to_owned()
    };
    log::info!(
        "allocator: libc={} policy={} — dynamic thresholds rise to the largest freed chunk, \
         which keeps thread arenas from returning memory (#16591)",
        libc_version(),
        policy
    );
    log::info!("{}", snapshot(std::process::id()).log_line("startup"));
}

#[cfg(not(target_os = "linux"))]
pub fn configure() {}

/// The monitor cadence from an env value: unset or unparsable is the default,
/// `0` disables the monitor.
#[must_use]
pub fn monitor_interval(env_value: Option<&str>) -> Option<Duration> {
    let secs: u64 = env_value
        .map(str::trim)
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MONITOR_INTERVAL.as_secs());
    (secs > 0).then_some(Duration::from_secs(secs))
}

/// One monitor pass: sample, trim, sample again. The second sample shows what
/// the trim released, so the retained share is observed rather than inferred.
#[must_use]
pub fn monitor_tick() -> (Snapshot, bool, Snapshot) {
    let pid = std::process::id();
    let before = snapshot(pid);
    let trimmed = trim_glibc();
    (before, trimmed, snapshot(pid))
}

fn log_tick(before: &Snapshot, trimmed: bool, after: &Snapshot) {
    log::info!("{}", before.log_line("monitor"));
    if trimmed {
        log::info!(
            "{} released_kb={}",
            after.log_line("monitor_after_trim"),
            before.rss_kb.saturating_sub(after.rss_kb)
        );
    }
}

/// Spawn the periodic monitor at a cadence of [`monitor_interval`]; a disabled
/// cadence (`None`) spawns nothing. The daemon drops the handle on purpose:
/// the loop runs until the process exits. Off Linux there is nothing to read,
/// so nothing is spawned.
#[cfg(target_os = "linux")]
pub fn spawn_monitor(interval: Option<Duration>) -> Option<tokio::task::JoinHandle<()>> {
    let interval = interval?;
    log::info!(
        "allocator: monitor loop starting (interval={}s) — one `allocator:` line per tick",
        interval.as_secs()
    );
    Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            match tokio::task::spawn_blocking(monitor_tick).await {
                Ok((before, trimmed, after)) => log_tick(&before, trimmed, &after),
                Err(e) => log::warn!("allocator: monitor tick failed: {e}"),
            }
        }
    }))
}

#[cfg(not(target_os = "linux"))]
pub fn spawn_monitor(_interval: Option<Duration>) -> Option<tokio::task::JoinHandle<()>> {
    None
}
