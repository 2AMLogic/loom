//! `loom-daemon allocator-probe` (Issue #16591) — sample one process's memory
//! from `/proc` on a fixed cadence, pair fresh in-process jemalloc counters
//! when the target PID owns the daemon IPC socket, and write the series as TSV.
//!
//! Reads `smaps_rollup` / `smaps` / `stat` without attaching, stopping or
//! signalling the target, and queries [`crate::types::Request::AllocatorStats`]
//! over the daemon's Unix socket with a bounded timeout when available. Against
//! a non-daemon PID, an older daemon that predates `AllocatorStats`, or off
//! Linux, the jemalloc columns degrade to `NA` and the `/proc` series continues.
//!
//! Contract: `# key=value` metadata lines, then a header line, then one row
//! per sample. `# daemon_started=` is the sampled process's wall-clock start
//! time (`NA` when `/proc/stat` has no `btime`), so `allocator-report` can
//! place the samples against the daemon's age on any host. Exit `0` once the
//! window has elapsed, exit `4` when the process ended or its PID was reused
//! first (the rows written so far are still valid — a PID change starts a new
//! window, so they are never continued).

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::allocator::{procfs, JemallocStats};

/// The sampled process ended, or its PID was reused, before the window closed.
pub(crate) const EXIT_PROCESS_CHANGED: i32 = 4;

/// Per-sample timeout for the optional `Request::AllocatorStats` socket query.
const IPC_STATS_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(clap::Args)]
pub(crate) struct AllocatorProbeArgs {
    /// PID of the process to sample. Default: the daemon that owns the pid
    /// file (`$LOOM_PID_FILE`, else the daemon pid file's usual location).
    #[arg(long)]
    pid: Option<u32>,

    /// How long to sample, in seconds (`0` writes a single immediate sample).
    #[arg(long, default_value_t = 1800)]
    duration_secs: u64,

    /// Seconds between two samples.
    #[arg(long, default_value_t = 5)]
    interval_secs: u64,

    /// Write the series to this file instead of stdout.
    #[arg(long, value_name = "PATH")]
    out: Option<PathBuf>,
}

pub(crate) const HEADER: &str = concat!(
    "epoch\tiso\trss_kb\tpss_kb\tanon_kb\tvmhwm_kb\tthreads\theap_regions\tfull_regions\t",
    "heap_committed_kb\theap_rss_kb\tmain_heap_rss_kb\tstacks_rss_kb\tother_anon_rss_kb\t",
    "file_rss_kb\tjemalloc_allocated_bytes\tjemalloc_active_bytes\tjemalloc_resident_bytes\t",
    "jemalloc_retained_bytes"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatsQueryOutcome {
    Matched(JemallocStats),
    Unavailable,
    UnsupportedByDaemon,
}

impl AllocatorProbeArgs {
    pub(crate) fn run(self) -> Result<()> {
        if self.interval_secs == 0 {
            bail!("--interval-secs must be at least 1");
        }
        let pid = self.pid.or_else(default_daemon_pid).with_context(|| {
            format!(
                "no --pid and no daemon pid file at {}",
                crate::daemon_pidfile::resolve_pid_file_path()
                    .map_or_else(|| "<unresolved>".to_owned(), |p| p.display().to_string())
            )
        })?;
        let start_ticks = procfs::start_time_ticks(pid)
            .with_context(|| format!("cannot read /proc/{pid}/stat"))?;
        procfs::proc_memory(pid)
            .with_context(|| format!("cannot read /proc/{pid}/smaps_rollup"))?;

        let socket_path = super::common::resolve_socket_path().ok();

        let out: Box<dyn Write> = match &self.out {
            Some(path) => Box::new(BufWriter::with_capacity(
                64 * 1024,
                std::fs::File::create(path)
                    .with_context(|| format!("cannot create {}", path.display()))?,
            )),
            None => Box::new(BufWriter::with_capacity(64 * 1024, std::io::stdout())),
        };
        let mut out = ProbeWriter { out, rows: 0 };
        writeln!(out.out, "# pid={pid}")?;
        writeln!(out.out, "# start_time_ticks={start_ticks}")?;
        writeln!(out.out, "# daemon_started={}", daemon_started(start_ticks))?;
        writeln!(out.out, "# interval_secs={}", self.interval_secs)?;
        writeln!(out.out, "# duration_secs={}", self.duration_secs)?;
        writeln!(out.out, "# started={}", chrono::Utc::now().to_rfc3339())?;
        writeln!(out.out, "# glibc_thread_heap_reservation_bytes={}", 64 * 1024 * 1024)?;
        writeln!(out.out, "{HEADER}")?;

        let deadline = Instant::now() + Duration::from_secs(self.duration_secs);
        let interval = Duration::from_secs(self.interval_secs);
        let mut next = Instant::now();
        let mut ipc_unsupported = false;
        loop {
            if procfs::start_time_ticks(pid).ok() != Some(start_ticks) {
                exit_process_changed(&mut out, pid);
            }
            let memory = match procfs::proc_memory(pid) {
                Ok(m) => m,
                Err(_) if procfs::start_time_ticks(pid).ok() != Some(start_ticks) => {
                    exit_process_changed(&mut out, pid);
                }
                Err(err) => return Err(err.into()),
            };
            let mappings = match procfs::mappings(pid) {
                Ok(m) => m,
                Err(_) if procfs::start_time_ticks(pid).ok() != Some(start_ticks) => {
                    exit_process_changed(&mut out, pid);
                }
                Err(err) => return Err(err.into()),
            };
            let breakdown = procfs::heap_breakdown(&mappings);
            let jemalloc = if ipc_unsupported {
                None
            } else if let Some(sock) = socket_path.as_deref() {
                match query_jemalloc_stats(sock, pid, IPC_STATS_TIMEOUT) {
                    StatsQueryOutcome::Matched(stats)
                        if procfs::start_time_ticks(pid).ok() == Some(start_ticks) =>
                    {
                        Some(stats)
                    }
                    StatsQueryOutcome::UnsupportedByDaemon => {
                        ipc_unsupported = true;
                        None
                    }
                    StatsQueryOutcome::Matched(_) | StatsQueryOutcome::Unavailable => None,
                }
            } else {
                None
            };
            let now = chrono::Utc::now();
            writeln!(out.out, "{}", format_row(now, &memory, &breakdown, jemalloc.as_ref()))?;
            out.rows += 1;
            out.out.flush()?;
            next += interval;
            if next >= deadline {
                break;
            }
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        writeln!(out.out, "# done rows={}", out.rows)?;
        out.out.flush()?;
        Ok(())
    }
}

fn exit_process_changed(out: &mut ProbeWriter, pid: u32) -> ! {
    let _ = writeln!(out.out, "# process_changed rows={}", out.rows);
    let _ = out.out.flush();
    eprintln!(
        "allocator-probe: pid {pid} ended or was reused after {} row(s); a PID change \
         starts a new window (#16591)",
        out.rows
    );
    let _ = std::io::stderr().flush();
    std::process::exit(EXIT_PROCESS_CHANGED);
}

/// The sampled process's wall-clock start time, so `allocator-report` can
/// place the samples against the daemon's age without this host's boot time.
fn daemon_started(start_ticks: u64) -> String {
    procfs::boot_time_epoch_secs()
        .and_then(|boot| procfs::start_time_wallclock(boot, start_ticks))
        .map_or_else(|| "NA".to_owned(), |t| t.to_rfc3339())
}

fn format_row(
    now: chrono::DateTime<chrono::Utc>,
    memory: &procfs::ProcMemory,
    breakdown: &procfs::HeapBreakdown,
    jemalloc: Option<&JemallocStats>,
) -> String {
    fn opt_u64(v: Option<u64>) -> String {
        v.map_or_else(|| "NA".to_owned(), |n| n.to_string())
    }
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        now.timestamp(),
        now.format("%H:%M:%S"),
        memory.rss_kb,
        opt_u64(memory.pss_kb),
        memory.anon_kb,
        opt_u64(memory.vm_hwm_kb),
        opt_u64(memory.threads.map(u64::from)),
        breakdown.heap_regions,
        breakdown.full_regions,
        breakdown.committed_kb,
        breakdown.rss_kb,
        breakdown.main_heap_rss_kb,
        breakdown.stacks_rss_kb,
        breakdown.other_anon_rss_kb,
        breakdown.file_rss_kb,
        opt_u64(jemalloc.map(|j| j.allocated_bytes)),
        opt_u64(jemalloc.map(|j| j.active_bytes)),
        opt_u64(jemalloc.map(|j| j.resident_bytes)),
        opt_u64(jemalloc.map(|j| j.retained_bytes)),
    )
}

/// Query [`crate::types::Request::AllocatorStats`] over the daemon's Unix
/// socket with a bounded timeout (#16591).
///
/// Only pairs counters when `Response::AllocatorStats.pid == expected_pid`.
/// Returns [`StatsQueryOutcome::UnsupportedByDaemon`] when an older daemon
/// rejects the unknown `AllocatorStats` request variant with `IPC_PROTOCOL_ERROR`,
/// allowing the caller to stop polling the socket for the rest of the window.
fn query_jemalloc_stats(
    socket_path: &Path,
    expected_pid: u32,
    timeout: Duration,
) -> StatsQueryOutcome {
    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;

        let Ok(mut stream) = UnixStream::connect(socket_path) else {
            return StatsQueryOutcome::Unavailable;
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let Ok(req_json) = serde_json::to_string(&crate::types::Request::AllocatorStats) else {
            return StatsQueryOutcome::Unavailable;
        };
        if stream.write_all(req_json.as_bytes()).is_err()
            || stream.write_all(b"\n").is_err()
            || stream.flush().is_err()
        {
            return StatsQueryOutcome::Unavailable;
        }
        let mut line = String::new();
        if BufReader::new(&stream)
            .read_line(&mut line)
            .ok()
            .filter(|&n| n > 0)
            .is_none()
        {
            return StatsQueryOutcome::Unavailable;
        }
        match serde_json::from_str::<crate::types::Response>(&line) {
            Ok(crate::types::Response::AllocatorStats {
                pid,
                stats: Some(stats),
            }) if pid == expected_pid => StatsQueryOutcome::Matched(stats),
            Ok(crate::types::Response::StructuredError(err))
                if err.code.0 == crate::errors::ErrorCode::IPC_PROTOCOL_ERROR =>
            {
                StatsQueryOutcome::UnsupportedByDaemon
            }
            _ => StatsQueryOutcome::Unavailable,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (socket_path, expected_pid, timeout);
        StatsQueryOutcome::Unavailable
    }
}

struct ProbeWriter {
    out: Box<dyn Write>,
    rows: u64,
}

fn default_daemon_pid() -> Option<u32> {
    crate::daemon_pidfile::resolve_pid_file_path()
        .and_then(|path| crate::daemon_pidfile::read_pid_file(&path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    fn sample_stats() -> JemallocStats {
        JemallocStats {
            epoch: 3,
            allocated_bytes: 12_582_912,
            active_bytes: 16_777_216,
            resident_bytes: 20_971_520,
            retained_bytes: 33_554_432,
            metadata_bytes: 2_097_152,
            mapped_bytes: 25_165_824,
        }
    }

    #[test]
    fn query_jemalloc_stats_pairs_only_matching_pid_and_flags_legacy_daemons() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let expected = sample_stats();

        let server = std::thread::spawn(move || {
            // 1st connection: matching PID 777
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: crate::types::Request = serde_json::from_str(&line).unwrap();
            assert!(matches!(req, crate::types::Request::AllocatorStats));
            let reply = serde_json::to_string(&crate::types::Response::AllocatorStats {
                pid: 777,
                stats: Some(expected),
            })
            .unwrap();
            writeln!(stream, "{reply}").unwrap();

            // 2nd connection: mismatched PID (daemon restarted under another PID)
            let (mut stream, _) = listener.accept().unwrap();
            line.clear();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let reply = serde_json::to_string(&crate::types::Response::AllocatorStats {
                pid: 888,
                stats: Some(expected),
            })
            .unwrap();
            writeln!(stream, "{reply}").unwrap();

            // 3rd connection: older daemon returning ipc_parse_error
            let (mut stream, _) = listener.accept().unwrap();
            line.clear();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let parse_err = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
            let reply = serde_json::to_string(&crate::types::Response::StructuredError(
                crate::errors::DaemonError::ipc_parse_error(&line, &parse_err),
            ))
            .unwrap();
            writeln!(stream, "{reply}").unwrap();
        });

        assert_eq!(
            query_jemalloc_stats(&sock, 777, Duration::from_secs(2)),
            StatsQueryOutcome::Matched(expected)
        );
        assert_eq!(
            query_jemalloc_stats(&sock, 777, Duration::from_secs(2)),
            StatsQueryOutcome::Unavailable
        );
        assert_eq!(
            query_jemalloc_stats(&sock, 777, Duration::from_secs(2)),
            StatsQueryOutcome::UnsupportedByDaemon
        );

        server.join().unwrap();
    }

    #[test]
    fn format_row_renders_paired_jemalloc_columns_and_na_when_absent() {
        let now = chrono::DateTime::from_timestamp(1_796_290_000, 0).unwrap();
        let mem = procfs::ProcMemory {
            rss_kb: 700_000,
            pss_kb: Some(690_000),
            anon_kb: 650_000,
            vm_hwm_kb: Some(900_000),
            threads: Some(40),
        };
        let breakdown = procfs::HeapBreakdown {
            other_anon_rss_kb: 648_000,
            stacks_rss_kb: 2_000,
            file_rss_kb: 50_000,
            ..Default::default()
        };
        let stats = sample_stats();
        let with_stats = format_row(now, &mem, &breakdown, Some(&stats));
        let cols: Vec<&str> = with_stats.split('\t').collect();
        assert_eq!(cols.len(), HEADER.split('\t').count());
        assert_eq!(&cols[15..19], &["12582912", "16777216", "20971520", "33554432"]);

        let without_stats = format_row(now, &mem, &breakdown, None);
        let na_cols: Vec<&str> = without_stats.split('\t').collect();
        assert_eq!(na_cols.len(), HEADER.split('\t').count());
        assert_eq!(&na_cols[15..19], &["NA", "NA", "NA", "NA"]);
    }
}
