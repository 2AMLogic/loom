//! Matched replay of the C-library allocation churn behind the residual glibc
//! arena growth of the v0.20.84 daemon (#16591, Pass 3).
//!
//! `#[global_allocator] = tikv_jemallocator::Jemalloc` leaves the bundled C
//! libraries (`libsqlite3-sys`, `zstd-sys`, `aws-lc-sys`, `ring`) on glibc
//! malloc, which opens an arena per concurrently allocating thread and keeps
//! each 64 MiB reservation once opened. This replays their churn — fresh
//! threads compressing with zstd and querying an in-memory SQLite database —
//! under glibc's defaults and again after `allocator::glibc::pin_c_library_arenas`,
//! each in a child test process because `mallopt` is process-wide and an
//! arena is never destroyed, and compares the 64 MiB reservations left behind.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use loom_daemon::allocator::{glibc, procfs};

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Threads allocating through the C libraries at the same time: past glibc's
/// default arena cap on a one-core host (8), below it on a production worker.
const CONCURRENT_THREADS: usize = 24;
/// Waves of fresh threads; each wave's threads take arenas anew.
const WAVES: usize = 4;

/// One thread's share of C-library churn: compress and decompress with the
/// bundled zstd, then open, fill and query an in-memory SQLite database.
fn churn_once(seed: u8) {
    let text: Vec<u8> = (0..256 * 1024)
        .map(|i: u32| (i.wrapping_mul(2_654_435_761) ^ u32::from(seed)) as u8)
        .collect();
    for _ in 0..4 {
        let compressed = zstd::bulk::compress(&text, 3).expect("zstd compress");
        let plain = zstd::bulk::decompress(&compressed, text.len()).expect("zstd decompress");
        assert_eq!(plain, text);
    }
    let db = rusqlite::Connection::open_in_memory().expect("open sqlite");
    db.execute_batch("PRAGMA cache_size = -64; CREATE TABLE t (a INTEGER, b TEXT);")
        .expect("create table");
    let mut insert = db
        .prepare("INSERT INTO t (a, b) VALUES (?1, ?2)")
        .expect("prepare insert");
    for i in 0..200 {
        insert
            .execute(rusqlite::params![i, format!("row-{seed}-{i}-{}", "x".repeat(64))])
            .expect("insert");
    }
    let mut select = db
        .prepare("SELECT count(*), sum(a) FROM t WHERE a % 7 = ?1")
        .expect("prepare select");
    for k in 0..7 {
        let (count, sum): (i64, i64) = select
            .query_row(rusqlite::params![k], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("select row");
        assert!(count > 0 && sum > 0);
    }
}

fn heaps() -> procfs::HeapBreakdown {
    procfs::heap_breakdown(&procfs::mappings(std::process::id()).expect("read own maps"))
}

fn memory() -> loom_daemon::allocator::procfs::ProcMemory {
    procfs::proc_memory(std::process::id()).expect("read own smaps_rollup")
}

/// The child half: pin glibc when `LOOM_GLIBC_CHURN_PIN=1`, run the churn, and
/// print one `glibc_churn:` result line for the parent to compare.
#[test]
#[ignore = "child half of c_library_churn_leaves_bounded_glibc_arenas_once_pinned; the parent runs it"]
fn c_library_churn_child() {
    let pin = std::env::var("LOOM_GLIBC_CHURN_PIN").as_deref() == Ok("1");
    let policy = pin.then(glibc::pin_c_library_arenas).flatten();
    let before = heaps();
    for wave in 0..WAVES {
        std::thread::scope(|scope| {
            for thread in 0..CONCURRENT_THREADS {
                let seed = (wave * CONCURRENT_THREADS + thread) as u8;
                scope.spawn(move || churn_once(seed));
            }
        });
    }
    let after = heaps();
    let mem_after = memory();
    println!(
        "glibc_churn: pin={pin} policy_applied={} regions_before={} regions_after={} \
         full_regions={} committed_kb={} heap_rss_kb={} main_heap_rss_kb={} rss_kb={} \
         anon_kb={}",
        policy.is_some(),
        before.heap_regions,
        after.heap_regions,
        after.full_regions,
        after.committed_kb,
        after.rss_kb,
        after.main_heap_rss_kb,
        mem_after.rss_kb,
        mem_after.anon_kb
    );
}

fn run_child(pin: &str) -> HashMap<String, String> {
    let exe = std::env::current_exe().expect("own test binary path");
    let output = Command::new(exe)
        .args([
            "--exact",
            "c_library_churn_child",
            "--ignored",
            "--nocapture",
        ])
        .env("LOOM_GLIBC_CHURN_PIN", pin)
        // The launcher's malloc tunables would change glibc's defaults for the control child
        // and pre-empt the pin in the other; start both from the same known environment.
        .env_remove("MALLOC_ARENA_MAX")
        .env_remove("MALLOC_ARENA_TEST")
        .env_remove("MALLOC_TOP_PAD_")
        .env_remove("MALLOC_TRIM_THRESHOLD_")
        .env_remove("MALLOC_MMAP_THRESHOLD_")
        .env_remove("MALLOC_MMAP_MAX_")
        .env_remove("MALLOC_PERTURB_")
        .env_remove("MALLOC_CHECK_")
        .env_remove("GLIBC_TUNABLES")
        .env_remove("LD_PRELOAD")
        .stdin(Stdio::null())
        .output()
        .expect("run the churn child");
    assert!(
        output.status.success(),
        "churn child (pin={pin}) failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    BufReader::new(output.stdout.as_slice())
        .lines()
        .map_while(Result::ok)
        .find_map(|line| line.strip_prefix("glibc_churn: ").map(str::to_owned))
        .map_or_else(HashMap::new, |line| {
            line.split_whitespace()
                .filter_map(|field| field.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        })
}

fn number(result: &HashMap<String, String>, key: &str) -> u64 {
    result[key].parse().expect("numeric result field")
}

#[test]
fn c_library_churn_leaves_bounded_glibc_arenas_once_pinned() {
    let control = run_child("0");
    let pinned = run_child("1");
    eprintln!("glibc_churn control: {control:?}");
    eprintln!("glibc_churn pinned:  {pinned:?}");

    let arena_max = u64::try_from(glibc::C_LIBRARY_ARENA_MAX).expect("positive arena cap");
    assert_eq!(pinned["policy_applied"], "true");
    assert_eq!(control["policy_applied"], "false");
    assert!(
        number(&control, "regions_after") > arena_max,
        "glibc's defaults opened an arena per thread under this churn"
    );
    assert!(
        number(&pinned, "regions_after") <= arena_max,
        "the pin bounds the arenas: regions_after={} heap_rss_kb={}",
        pinned["regions_after"],
        pinned["heap_rss_kb"]
    );
}
