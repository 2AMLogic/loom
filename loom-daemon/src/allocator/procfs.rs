//! Read-only `/proc` readers shared by the daemon's periodic `allocator:`
//! monitor (on its own PID) and the `allocator-probe` subcommand (against any
//! PID). Everything here opens files under `/proc/<pid>/` for reading only:
//! nothing attaches, stops or signals the target, so it is safe against the
//! production daemon (#16591).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use chrono::{DateTime, Utc};

/// `smaps_rollup`/`status` figures for one process, in KiB as the kernel
/// reports them. `pss_kb` is `None` when the rollup file is unreadable (older
/// kernels); `Rss`/`Anonymous` then come from `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcMemory {
    pub rss_kb: u64,
    pub pss_kb: Option<u64>,
    pub anon_kb: u64,
    pub vm_hwm_kb: Option<u64>,
    pub threads: Option<u32>,
}

/// One VMA from `/proc/<pid>/smaps`, with its resident size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub start: u64,
    pub end: u64,
    pub perms: String,
    /// Empty for anonymous mappings; `[heap]`, `[stack]` or a path otherwise.
    pub path: String,
    pub rss_kb: u64,
}

impl Mapping {
    /// Size in bytes.
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        self.end - self.start
    }
}

/// Resident bytes grouped by what owns them (#16591).
///
/// The `heap_*` fields describe glibc's non-main arenas. On 64-bit Linux a
/// thread arena lives in `HEAP_MAX_SIZE` (64 MiB) aligned reservations that
/// glibc grows by `mprotect`-ing the reservation's PROT_NONE tail, so a
/// reservation is recognised by its anonymous VMAs summing to exactly 64 MiB
/// with one of them starting at the 64 MiB boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeapBreakdown {
    /// glibc thread-heap reservations, full or partial.
    pub heap_regions: u32,
    /// Reservations whose 64 MiB are all committed: the arena had to open
    /// another heap to keep allocating.
    pub full_regions: u32,
    /// Readable/writable bytes inside the thread-heap reservations.
    pub committed_kb: u64,
    /// Resident bytes inside the thread-heap reservations.
    pub rss_kb: u64,
    /// Resident bytes of `[heap]`, the main arena's `brk` area.
    pub main_heap_rss_kb: u64,
    /// Resident bytes of thread stacks (anonymous `rw` VMAs of about Rust's
    /// default thread stack size).
    pub stacks_rss_kb: u64,
    /// Resident anonymous bytes that are neither a thread heap, the main
    /// heap nor a thread stack (private large mappings, the main stack).
    pub other_anon_rss_kb: u64,
    /// Resident file-backed bytes (the binary, shared libraries).
    pub file_rss_kb: u64,
}

/// glibc `HEAP_MAX_SIZE` on 64-bit Linux (`2 * DEFAULT_MMAP_THRESHOLD_MAX`).
const HEAP_MAX_SIZE: u64 = 64 * 1024 * 1024;
/// Rust's default thread stack size, within one guard page.
const THREAD_STACK_SIZE: u64 = 2 * 1024 * 1024;

#[derive(Default)]
struct Reservation {
    bytes: u64,
    committed: u64,
    rss_kb: u64,
}

fn proc_dir(pid: u32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}"))
}

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse().ok())
}

/// Read `Rss`, `Pss` and `Anonymous` from `/proc/<pid>/smaps_rollup`, falling
/// back to the `status` equivalents, plus `VmHWM` and `Threads`.
pub fn proc_memory(pid: u32) -> std::io::Result<ProcMemory> {
    let dir = proc_dir(pid);
    let rollup = std::fs::read_to_string(dir.join("smaps_rollup")).ok();
    let status = std::fs::read_to_string(dir.join("status"))?;
    let rss_kb = rollup
        .as_deref()
        .and_then(|t| field(t, "Rss:"))
        .or_else(|| field(&status, "VmRSS:"));
    let anon_kb = rollup
        .as_deref()
        .and_then(|t| field(t, "Anonymous:"))
        .or_else(|| field(&status, "RssAnon:"));
    let (Some(rss_kb), Some(anon_kb)) = (rss_kb, anon_kb) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("rss/anon missing from /proc/{pid}/smaps_rollup and status"),
        ));
    };
    Ok(ProcMemory {
        rss_kb,
        pss_kb: rollup.as_deref().and_then(|t| field(t, "Pss:")),
        anon_kb,
        vm_hwm_kb: field(&status, "VmHWM:"),
        threads: field(&status, "Threads:").map(|t| t as u32),
    })
}

/// Every VMA of `pid` with its resident size, from `/proc/<pid>/smaps`.
pub fn mappings(pid: u32) -> std::io::Result<Vec<Mapping>> {
    let file = File::open(proc_dir(pid).join("smaps"))?;
    let mut out: Vec<Mapping> = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        // Header: "start-end perms offset major:minor inode  path" (path optional).
        let is_header = line.split_once(' ').is_some_and(|(range, _)| {
            range.contains('-') && range.starts_with(|c: char| c.is_ascii_hexdigit())
        });
        if is_header {
            let mut fields = line.split_whitespace();
            let (Some(range), Some(perms)) = (fields.next(), fields.next()) else {
                continue;
            };
            let Some((start, end)) = range.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(end)) =
                (u64::from_str_radix(start, 16), u64::from_str_radix(end, 16))
            else {
                continue;
            };
            out.push(Mapping {
                start,
                end,
                perms: perms.to_owned(),
                path: fields.nth(3).unwrap_or_default().to_owned(),
                rss_kb: 0,
            });
        } else if let Some(rss) = line.strip_prefix("Rss:") {
            if let Some(kb) = rss.split_whitespace().next() {
                if let (Some(last), Ok(kb)) = (out.last_mut(), kb.parse::<u64>()) {
                    last.rss_kb = kb;
                }
            }
        }
    }
    Ok(out)
}

/// Group the mappings' resident bytes by owner (see [`HeapBreakdown`]).
#[must_use]
pub fn heap_breakdown(mappings: &[Mapping]) -> HeapBreakdown {
    let mut out = HeapBreakdown::default();
    let mut reservations: HashMap<u64, Reservation> = HashMap::new();
    let mut starts_at_base = Vec::new();
    for m in mappings {
        if m.path == "[heap]" {
            out.main_heap_rss_kb += m.rss_kb;
            continue;
        }
        if m.path == "[stack]" {
            out.other_anon_rss_kb += m.rss_kb;
            continue;
        }
        if !m.path.is_empty() {
            out.file_rss_kb += m.rss_kb;
            continue;
        }
        if m.perms.starts_with("rw")
            && (THREAD_STACK_SIZE - 64 * 1024..=THREAD_STACK_SIZE).contains(&m.size_bytes())
        {
            out.stacks_rss_kb += m.rss_kb;
            continue;
        }
        let base = m.start & !(HEAP_MAX_SIZE - 1);
        let r = reservations.entry(base).or_default();
        r.bytes += m.size_bytes();
        if m.perms.starts_with("rw") {
            r.committed += m.size_bytes();
        }
        r.rss_kb += m.rss_kb;
        if m.start == base {
            starts_at_base.push(base);
        }
    }
    starts_at_base.sort_unstable();
    for (base, r) in reservations {
        let is_heap = r.bytes == HEAP_MAX_SIZE && starts_at_base.binary_search(&base).is_ok();
        if !is_heap {
            out.other_anon_rss_kb += r.rss_kb;
            continue;
        }
        out.heap_regions += 1;
        out.committed_kb += r.committed / 1024;
        out.rss_kb += r.rss_kb;
        if r.committed == HEAP_MAX_SIZE {
            out.full_regions += 1;
        }
    }
    out
}

/// Field 22 of `/proc/<pid>/stat`: the process's start time in clock ticks
/// since boot. A changed value means the PID now belongs to a new process.
pub fn start_time_ticks(pid: u32) -> std::io::Result<u64> {
    parse_start_time_ticks(&std::fs::read_to_string(proc_dir(pid).join("stat"))?)
}

/// [`start_time_ticks`] over an already-read `stat` line.
pub fn parse_start_time_ticks(stat: &str) -> std::io::Result<u64> {
    // The comm field is parenthesised and may contain spaces and ')': after the
    // final ')' the fields are space-separated, and starttime is the 20th
    // (state, ppid, pgrp, session, tty_nr, tpgid, flags, minflt, cminflt,
    // majflt, cmajflt, utime, stime, cutime, cstime, priority, nice,
    // num_threads, itrealvalue, starttime).
    let rest = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "no ')' in stat"))?;
    rest.split_whitespace()
        .nth(19)
        .and_then(|t| t.parse().ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "stat has no starttime")
        })
}

/// `/proc/stat`'s `btime`: this host's boot time in epoch seconds.
pub fn boot_time_epoch_secs() -> Option<i64> {
    parse_boot_time_epoch_secs(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// [`boot_time_epoch_secs`] over an already-read `/proc/stat`.
#[must_use]
pub fn parse_boot_time_epoch_secs(stat: &str) -> Option<i64> {
    stat.lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|secs| secs.trim().parse().ok())
}

/// Linux's fixed `CLK_TCK` for `/proc/<pid>/stat` field 22, the rate
/// `starttime` is counted in (100 Hz on every architecture glibc supports).
const CLK_TCK: i64 = 100;

/// The wall-clock instant at which a process whose `starttime` is `ticks`
/// clock ticks since boot began, on a host that booted at `boot_epoch_secs`.
#[must_use]
pub fn start_time_wallclock(boot_epoch_secs: i64, ticks: u64) -> Option<DateTime<Utc>> {
    let ticks = i64::try_from(ticks).ok()?;
    let secs = boot_epoch_secs.checked_add(ticks / CLK_TCK)?;
    let nanos = (ticks % CLK_TCK) * (1_000_000_000 / CLK_TCK);
    DateTime::<Utc>::from_timestamp(secs, nanos as u32)
}
