//! `loom-daemon allocator-probe` (Issue #16591) — sample one process's memory
//! from `/proc` on a fixed cadence and write the series as TSV.
//!
//! This is the external half of the investigation: it reads the same
//! `smaps_rollup` figures and the same glibc-heap breakdown as the daemon's
//! own `allocator:` log line, but against a daemon that predates that line, and
//! without attaching, stopping or signalling it. The October report sampled
//! with a scratch script; this makes the cadence and the columns repeatable.
//!
//! Contract: `# key=value` metadata lines, then a header line, then one row
//! per sample. Exit `0` once the window has elapsed, exit `4` when the process
//! ended or its PID was reused first (the rows written so far are still
//! valid — a PID change starts a new window, so they are never continued).

use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::allocator::procfs;

/// The sampled process ended, or its PID was reused, before the window closed.
pub(crate) const EXIT_PROCESS_CHANGED: i32 = 4;

#[derive(clap::Args)]
pub(crate) struct AllocatorProbeArgs {
    /// PID of the process to sample. Default: the daemon that owns the pid
    /// file (`$LOOM_PID_FILE`, else the daemon pid file's usual location).
    #[arg(long)]
    pid: Option<u32>,

    /// How long to sample, in seconds.
    #[arg(long, default_value_t = 1800)]
    duration_secs: u64,

    /// Seconds between two samples.
    #[arg(long, default_value_t = 5)]
    interval_secs: u64,

    /// Write the series to this file instead of stdout.
    #[arg(long, value_name = "PATH")]
    out: Option<PathBuf>,
}

const HEADER: &str = concat!(
    "epoch\tiso\trss_kb\tpss_kb\tanon_kb\tvmhwm_kb\tthreads\theap_regions\tfull_regions\t",
    "heap_committed_kb\theap_rss_kb\tmain_heap_rss_kb\tstacks_rss_kb\tother_anon_rss_kb\tfile_rss_kb"
);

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
        writeln!(out.out, "# interval_secs={}", self.interval_secs)?;
        writeln!(out.out, "# duration_secs={}", self.duration_secs)?;
        writeln!(out.out, "# started={}", chrono::Utc::now().to_rfc3339())?;
        writeln!(out.out, "# glibc_thread_heap_reservation_bytes={}", 64 * 1024 * 1024)?;
        writeln!(out.out, "{HEADER}")?;

        let deadline = Instant::now() + Duration::from_secs(self.duration_secs);
        let interval = Duration::from_secs(self.interval_secs);
        let mut next = Instant::now();
        loop {
            if procfs::start_time_ticks(pid).ok() != Some(start_ticks) {
                writeln!(out.out, "# process_changed rows={}", out.rows)?;
                out.out.flush()?;
                eprintln!(
                    "allocator-probe: pid {pid} ended or was reused after {} row(s); a PID change \
                     starts a new window (#16591)",
                    out.rows
                );
                std::io::stderr().flush()?;
                std::process::exit(EXIT_PROCESS_CHANGED);
            }
            let memory = procfs::proc_memory(pid)?;
            let breakdown = procfs::heap_breakdown(&procfs::mappings(pid)?);
            writeln!(
                out.out,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                chrono::Utc::now().timestamp(),
                chrono::Utc::now().format("%H:%M:%S"),
                memory.rss_kb,
                memory.pss_kb.map_or("NA".to_owned(), |p| p.to_string()),
                memory.anon_kb,
                memory.vm_hwm_kb.map_or("NA".to_owned(), |p| p.to_string()),
                memory.threads.map_or("NA".to_owned(), |t| t.to_string()),
                breakdown.heap_regions,
                breakdown.full_regions,
                breakdown.committed_kb,
                breakdown.rss_kb,
                breakdown.main_heap_rss_kb,
                breakdown.stacks_rss_kb,
                breakdown.other_anon_rss_kb,
                breakdown.file_rss_kb,
            )?;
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

struct ProbeWriter {
    out: Box<dyn Write>,
    rows: u64,
}

fn default_daemon_pid() -> Option<u32> {
    crate::daemon_pidfile::resolve_pid_file_path()
        .and_then(|path| crate::daemon_pidfile::read_pid_file(&path))
}
