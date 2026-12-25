use std::time::Duration;

use crate::allocator::procfs::{
    self, heap_breakdown, parse_boot_time_epoch_secs, parse_start_time_ticks, start_time_wallclock,
    Mapping,
};
use crate::allocator::{monitor_interval, JemallocStats, Snapshot, DEFAULT_MONITOR_INTERVAL};

fn mib(n: u64) -> u64 {
    n * 1024 * 1024
}

#[test]
fn boot_time_and_start_ticks_resolve_to_a_wall_clock_instant() {
    let stat = "cpu  1 2 3 4 5 6 7 8 9 10 11\nbtime 1700000000\nprocesses 42\n";
    assert_eq!(parse_boot_time_epoch_secs(stat), Some(1_700_000_000));
    assert_eq!(parse_boot_time_epoch_secs("cpu  1 2 3 4\n"), None);

    // 15,000 ticks at the Linux `CLK_TCK` of 100 is 150 s after boot.
    let started = start_time_wallclock(1_700_000_000, 15_000).expect("wall-clock start");
    assert_eq!(started.to_rfc3339(), "2023-11-14T22:15:50+00:00");
    assert_eq!(
        start_time_wallclock(1_700_000_000, 0).map(|t| t.timestamp()),
        Some(1_700_000_000)
    );
}

fn mapping(start: u64, len: u64, perms: &str, path: &str, rss_kb: u64) -> Mapping {
    Mapping {
        start,
        end: start + len,
        perms: perms.to_owned(),
        path: path.to_owned(),
        rss_kb,
    }
}

#[test]
fn heap_breakdown_classifies_glibc_thread_heaps() {
    let base_a = 0x7b78_0000_0000;
    let base_b = 0x7b78_0400_0000;
    let maps = vec![
        // A partial heap: a 1 MiB readable head and its PROT_NONE tail.
        mapping(base_a, mib(1), "rw-p", "", 512),
        mapping(base_a + mib(1), mib(63), "---p", "", 0),
        // A full heap: all 64 MiB readable.
        mapping(base_b, mib(64), "rw-p", "", 65_536),
        // The main arena.
        mapping(0x5555_5580_0000, mib(41), "rw-p", "[heap]", 41_080),
        // A thread stack with its guard page.
        mapping(0x7ffd_0000_0000, 4096, "---p", "", 0),
        mapping(0x7ffd_0000_1000, mib(2) - 4096, "rw-p", "", 120),
        // A private large mapping, neither aligned nor a reservation.
        mapping(0x7f00_0001_0000, mib(1), "rw-p", "", 256),
        // The binary.
        mapping(0x5555_5540_0000, 4096, "r-xp", "/usr/bin/loom-daemon", 1_000),
    ];
    let b = heap_breakdown(&maps);
    assert_eq!(
        b,
        procfs::HeapBreakdown {
            heap_regions: 2,
            full_regions: 1,
            committed_kb: 1024 + 65_536,
            rss_kb: 512 + 65_536,
            main_heap_rss_kb: 41_080,
            stacks_rss_kb: 120,
            other_anon_rss_kb: 256,
            file_rss_kb: 1_000,
        }
    );
}

#[test]
fn heap_breakdown_does_not_take_an_unaligned_reservation_for_a_heap() {
    // 64 MiB of anonymous memory that does not start on the 64 MiB boundary:
    // not a glibc heap, whatever its size.
    let base = 0x7b78_0800_0000;
    let maps = vec![
        mapping(base + 65_536, mib(32), "rw-p", "", 1_024),
        mapping(base + 65_536 + mib(32), mib(32) - 65_536, "---p", "", 0),
    ];
    let b = heap_breakdown(&maps);
    assert_eq!(b.heap_regions, 0);
    assert_eq!(b.rss_kb, 0);
    assert_eq!(b.other_anon_rss_kb, 1_024);
}

#[test]
fn start_time_is_read_past_a_comm_with_spaces_and_parens() {
    let stat = "123 (worker (2) a b) S 989 123 456 0 -1 4194560 100 0 0 0 15 3 0 0 20 0 3 0 5056639 4000000";
    assert_eq!(parse_start_time_ticks(stat).unwrap(), 5_056_639);
    assert!(parse_start_time_ticks("123 no comm").is_err());
}

#[test]
fn snapshot_log_line_renders_jemalloc_counters_and_na_fallbacks() {
    let snap = Snapshot {
        pid: 4242,
        memory: Some(procfs::ProcMemory {
            rss_kb: 716_056,
            pss_kb: Some(701_200),
            anon_kb: 669_224,
            vm_hwm_kb: Some(963_820),
            threads: Some(48),
        }),
        glibc_heaps: Some(procfs::HeapBreakdown {
            heap_regions: 127,
            full_regions: 0,
            committed_kb: 206_476,
            rss_kb: 196_996,
            ..procfs::HeapBreakdown::default()
        }),
        jemalloc: Some(JemallocStats {
            epoch: 7,
            allocated_bytes: 52_428_800,
            active_bytes: 67_108_864,
            resident_bytes: 83_886_080,
            retained_bytes: 134_217_728,
            metadata_bytes: 6_291_456,
            mapped_bytes: 100_663_296,
        }),
    };
    assert_eq!(
        snap.log_line("periodic"),
        "allocator: site=periodic pid=4242 rss_kb=716056 pss_kb=701200 anon_kb=669224 \
         vmhwm_kb=963820 threads=48 heap_regions=127 heap_rss_kb=196996 \
         glibc_arena_max=NA glibc_trim_threshold_bytes=NA glibc_mmap_threshold_bytes=NA \
         jemalloc_epoch=7 allocated_bytes=52428800 active_bytes=67108864 \
         resident_bytes=83886080 retained_bytes=134217728 metadata_bytes=6291456 \
         mapped_bytes=100663296"
    );

    let empty = Snapshot {
        pid: 99,
        memory: None,
        glibc_heaps: None,
        jemalloc: None,
    };
    assert_eq!(
        empty.log_line("startup"),
        "allocator: site=startup pid=99 rss_kb=NA pss_kb=NA anon_kb=NA vmhwm_kb=NA \
         threads=NA heap_regions=NA heap_rss_kb=NA glibc_arena_max=NA \
         glibc_trim_threshold_bytes=NA glibc_mmap_threshold_bytes=NA jemalloc_epoch=NA \
         allocated_bytes=NA active_bytes=NA resident_bytes=NA retained_bytes=NA \
         metadata_bytes=NA mapped_bytes=NA"
    );
}

#[test]
fn monitor_interval_takes_cadence_from_env_and_zero_disables_it() {
    assert_eq!(monitor_interval(None), Some(DEFAULT_MONITOR_INTERVAL));
    assert_eq!(monitor_interval(Some("  ")), Some(DEFAULT_MONITOR_INTERVAL));
    assert_eq!(monitor_interval(Some("not-a-number")), Some(DEFAULT_MONITOR_INTERVAL));
    assert_eq!(monitor_interval(Some("0")), None);
    assert_eq!(monitor_interval(Some(" 0 ")), None);
    assert_eq!(monitor_interval(Some(" 90 ")), Some(Duration::from_secs(90)));
}

#[cfg(target_os = "linux")]
#[test]
fn proc_readers_describe_the_running_process() {
    let pid = std::process::id();
    let memory = procfs::proc_memory(pid).unwrap();
    assert!(memory.rss_kb > 0 && memory.anon_kb > 0 && memory.rss_kb >= memory.anon_kb);
    assert!(memory.pss_kb.is_some_and(|p| p > 0 && p <= memory.rss_kb));
    assert!(memory.threads.is_some_and(|t| t >= 1));
    let maps = procfs::mappings(pid).unwrap();
    assert!(maps.iter().any(|m| !m.path.is_empty()));
    assert!(maps.iter().all(|m| m.end > m.start));
    let breakdown = heap_breakdown(&maps);
    let anon_resident: u64 = breakdown.rss_kb
        + breakdown.main_heap_rss_kb
        + breakdown.stacks_rss_kb
        + breakdown.other_anon_rss_kb;
    assert!(
        anon_resident <= memory.anon_kb + 65_536,
        "{anon_resident} vs {}",
        memory.anon_kb
    );
    assert!(procfs::start_time_ticks(pid).unwrap() > 0);
}
