//! Integration and regression tests for in-process jemalloc counters and the
//! child-process execution path under the daemon's linked jemalloc (#16591).
//!
//! Mirrors `loom-daemon/src/main.rs` by installing `tikv_jemallocator::Jemalloc`
//! as `#[global_allocator]` on Linux so `allocator::jemalloc` exercises the
//! exact prefixed `_rjem_mallctl` counters the production daemon runs.

#![cfg(target_os = "linux")]

use std::hint::black_box;
use std::time::Duration;

use loom_daemon::allocator::{self, procfs, Snapshot};
use serial_test::serial;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn ensure_reader() {
    allocator::jemalloc::install_global_reader();
}

#[test]
#[serial]
fn jemalloc_stats_reflect_live_allocation_and_free() {
    ensure_reader();

    let before = allocator::jemalloc_stats()
        .expect("jemalloc stats must be readable when Jemalloc is global_allocator");
    assert!(before.allocated_bytes > 0);
    assert!(before.active_bytes >= before.allocated_bytes);
    assert!(before.resident_bytes >= before.active_bytes);

    // Hold 16 MiB across 256 x 64 KiB heap allocations so `stats.allocated`
    // and `stats.active` must advance by ~16 MiB after an `epoch` refresh.
    let held: Vec<Box<[u8; 65_536]>> = (0..256).map(|i| Box::new([i as u8; 65_536])).collect();
    black_box(&held);

    let during = allocator::jemalloc_stats().expect("stats readable while holding 16 MiB");
    assert!(
        during.epoch > before.epoch,
        "each read must advance jemalloc's stats epoch ({} -> {})",
        before.epoch,
        during.epoch
    );
    let grown = during
        .allocated_bytes
        .saturating_sub(before.allocated_bytes);
    assert!(
        grown >= 15 * 1024 * 1024,
        "expected >= 15 MiB growth in stats.allocated, got {grown} bytes (before={}, during={})",
        before.allocated_bytes,
        during.allocated_bytes
    );
    assert!(during.active_bytes >= during.allocated_bytes);
    assert!(during.resident_bytes >= during.active_bytes);

    let snap = Snapshot::capture(std::process::id());
    assert!(snap.memory.is_some());
    assert!(snap.jemalloc.is_some());
    let line = snap.log_line("test");
    assert!(line.contains("allocated_bytes="), "{line}");
    assert!(!line.contains("allocated_bytes=NA"), "{line}");

    drop(held);

    let after = allocator::jemalloc_stats().expect("stats readable after drop");
    assert!(after.epoch > during.epoch);
    let released = during.allocated_bytes.saturating_sub(after.allocated_bytes);
    assert!(
        released >= 15 * 1024 * 1024,
        "expected >= 15 MiB release in stats.allocated after drop, got {released} bytes \
         (during={}, after={})",
        during.allocated_bytes,
        after.allocated_bytes
    );
}

#[test]
#[serial]
fn run_bounded_churn_keeps_live_heap_flat_under_jemalloc() {
    ensure_reader();

    // Warm up runtime and blocking pool once before measuring baseline.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let out = tokio::task::spawn_blocking(|| one_child_output(4096))
            .await
            .unwrap();
        assert_eq!(out, 4096);
    });

    let baseline = allocator::jemalloc_stats().expect("jemalloc stats readable");

    // 8 concurrent workers x 20 iterations = 160 child processes through
    // `proc_exec::run_bounded`, mixing 1..192 KiB outputs with ~2.5 MiB bursts.
    runtime.block_on(async {
        let workers: Vec<_> = (0..8u64)
            .map(|seed| {
                tokio::spawn(async move {
                    let mut state = 0x2545_f491_4f6c_dd1du64 ^ seed.wrapping_mul(0x9e37_79b9);
                    for i in 0..20usize {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        let big = i % 10 == 0;
                        let span: u64 = if big { 3 << 20 } else { 192 << 10 };
                        let bytes = (1024 + (state >> 20) % span) as usize;
                        let out = tokio::task::spawn_blocking(move || one_child_output(bytes))
                            .await
                            .unwrap();
                        assert_eq!(out, bytes);
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.await.unwrap();
        }
    });

    let after = allocator::jemalloc_stats().expect("jemalloc stats readable after churn");
    let live_delta = after
        .allocated_bytes
        .saturating_sub(baseline.allocated_bytes);
    assert!(
        live_delta < 4 * 1024 * 1024,
        "live allocated bytes must stay flat across 160 run_bounded children: \
         baseline={} after={} delta={live_delta}",
        baseline.allocated_bytes,
        after.allocated_bytes
    );
}

#[test]
#[serial]
fn allocator_probe_pairs_live_jemalloc_counters_for_matching_pid() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    ensure_reader();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("daemon.sock");
    let out_tsv = dir.path().join("probe.tsv");
    let listener = UnixListener::bind(&sock).unwrap();
    let self_pid = std::process::id();

    // Hold 8 MiB live so the paired counters reflect an unmistakable allocation.
    let held = vec![42u8; 8 * 1024 * 1024];
    black_box(&held);

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let req: loom_daemon::types::Request = serde_json::from_str(&line).unwrap();
        assert!(matches!(req, loom_daemon::types::Request::AllocatorStats));
        let reply = serde_json::to_string(&loom_daemon::types::Response::AllocatorStats {
            pid: self_pid,
            stats: allocator::jemalloc_stats(),
        })
        .unwrap();
        writeln!(stream, "{reply}").unwrap();
    });

    let status = std::process::Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args([
            "allocator-probe",
            "--pid",
            &self_pid.to_string(),
            "--duration-secs",
            "0",
            "--interval-secs",
            "1",
            "--out",
            out_tsv.to_str().unwrap(),
        ])
        .env("LOOM_SOCKET_PATH", &sock)
        .status()
        .expect("run loom-daemon allocator-probe");
    assert!(status.success(), "allocator-probe exited with {status}");
    server.join().unwrap();

    let content = std::fs::read_to_string(&out_tsv).unwrap();
    let data_lines: Vec<&str> = content.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(data_lines.len(), 2, "expected header + 1 row:\n{content}");
    let header_cols: Vec<&str> = data_lines[0].split('\t').collect();
    let row_cols: Vec<&str> = data_lines[1].split('\t').collect();
    assert_eq!(header_cols.len(), 19);
    assert_eq!(row_cols.len(), 19);
    assert_eq!(
        &header_cols[15..19],
        &[
            "jemalloc_allocated_bytes",
            "jemalloc_active_bytes",
            "jemalloc_resident_bytes",
            "jemalloc_retained_bytes"
        ]
    );
    let rss_kb: u64 = row_cols[2].parse().expect("numeric rss_kb");
    let allocated: u64 = row_cols[15]
        .parse()
        .expect("numeric jemalloc_allocated_bytes");
    let active: u64 = row_cols[16].parse().expect("numeric jemalloc_active_bytes");
    let resident: u64 = row_cols[17]
        .parse()
        .expect("numeric jemalloc_resident_bytes");
    let _retained: u64 = row_cols[18]
        .parse()
        .expect("numeric jemalloc_retained_bytes");
    assert!(rss_kb > 0);
    assert!(allocated >= 8 * 1024 * 1024, "expected >= 8 MiB allocated, got {allocated}");
    assert!(active >= allocated);
    assert!(resident >= active);

    drop(held);
}

/// Full 20,000-child repeatable regression workload (#16591), matching PR
/// #16615's `replay_run_bounded_churn` shape (8 concurrent `spawn_blocking`
/// workers x `LOOM_ALLOCATOR_REPLAY_ITERS` iterations, default 2,500 = 20,000
/// children; 1 KiB..192 KiB per child, every 40th up to 3 MiB) under the
/// daemon's linked jemalloc.
#[test]
#[serial]
#[ignore = "long-running 20,000-child jemalloc regression replay (#16591); run with --ignored --nocapture"]
fn replay_run_bounded_churn_jemalloc() {
    ensure_reader();
    let iters_per_worker: usize = std::env::var("LOOM_ALLOCATOR_REPLAY_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_500);
    let workers_count: usize = 8;
    let total_children = workers_count * iters_per_worker;
    let pid = std::process::id();
    eprintln!(
        "replay_jemalloc: pid={pid} workers={workers_count} iters_per_worker={iters_per_worker} \
         total_children={total_children}"
    );
    eprintln!("{}", Snapshot::capture(pid).log_line("replay_start"));
    let report_every = (iters_per_worker / 12).max(1);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let workers: Vec<_> = (0..workers_count)
            .map(|worker_idx| {
                tokio::spawn(async move {
                    let mut state =
                        0x2545_f491_4f6c_dd1du64 ^ (worker_idx as u64).wrapping_mul(0x9e37_79b9);
                    for i in 1..=iters_per_worker {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        let big = i % 40 == 0;
                        let span: u64 = if big { 3 << 20 } else { 192 << 10 };
                        let bytes = (1024 + (state >> 20) % span) as usize;
                        let out = tokio::task::spawn_blocking(move || one_child_output(bytes))
                            .await
                            .unwrap();
                        assert_eq!(out, bytes);
                        if worker_idx == 0 && i % report_every == 0 {
                            eprintln!(
                                "{}",
                                Snapshot::capture(pid).log_line(&format!("replay_step_{i}"))
                            );
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.await.unwrap();
        }
    });
    let end_snap = Snapshot::capture(pid);
    let maps = procfs::mappings(pid).expect("read /proc/self/smaps");
    let breakdown = procfs::heap_breakdown(&maps);
    eprintln!("{}", end_snap.log_line("replay_end"));
    eprintln!(
        "replay_end_breakdown: heap_regions={} other_anon_rss_kb={} main_heap_rss_kb={} \
         stacks_rss_kb={} file_rss_kb={}",
        breakdown.heap_regions,
        breakdown.other_anon_rss_kb,
        breakdown.main_heap_rss_kb,
        breakdown.stacks_rss_kb,
        breakdown.file_rss_kb
    );
}

fn one_child_output(bytes: usize) -> usize {
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", &format!("head -c {bytes} /dev/zero | tr '\\0' x")]);
    let output = loom_daemon::proc_exec::run_bounded(cmd, Duration::from_secs(60))
        .expect("the child starts")
        .output()
        .expect("it exits before the deadline");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(text.len(), bytes);
    text.len() + output.stderr.len()
}
