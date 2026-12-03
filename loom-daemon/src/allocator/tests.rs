use super::*;
use crate::allocator::procfs::{heap_breakdown, parse_start_time_ticks, Mapping};

const FIXTURE: &str = "<malloc version=\"1\">\n\
<heap nr=\"0\">\n<sizes>\n</sizes>\n\
<total type=\"fast\" count=\"0\" size=\"0\"/>\n\
<total type=\"rest\" count=\"1\" size=\"125792\"/>\n\
<system type=\"current\" size=\"135168\"/>\n\
<system type=\"max\" size=\"135168\"/>\n\
<aspace type=\"total\" size=\"135168\"/>\n\
<aspace type=\"mprotect\" size=\"135168\"/>\n\
</heap>\n\
<heap nr=\"1\">\n<sizes>\n<unsorted from=\"65\" to=\"80\" total=\"145\" count=\"2\"/>\n</sizes>\n\
<total type=\"fast\" count=\"6\" size=\"480\"/>\n\
<total type=\"rest\" count=\"3\" size=\"20000\"/>\n\
<system type=\"current\" size=\"1048576\"/>\n\
<system type=\"max\" size=\"1048576\"/>\n\
<aspace type=\"total\" size=\"67108864\"/>\n\
<aspace type=\"mprotect\" size=\"1048576\"/>\n\
</heap>\n\
<total type=\"fast\" count=\"6\" size=\"480\"/>\n\
<total type=\"rest\" count=\"4\" size=\"145792\"/>\n\
<total type=\"mmap\" count=\"1\" size=\"2097152\"/>\n\
<system type=\"current\" size=\"1183744\"/>\n\
<system type=\"max\" size=\"1183744\"/>\n\
<aspace type=\"total\" size=\"67239936\"/>\n\
<aspace type=\"mprotect\" size=\"1183744\"/>\n\
</malloc>\n";

#[test]
fn parse_malloc_info_reads_the_process_block_after_the_last_heap() {
    let totals = parse_malloc_info(FIXTURE).expect("well-formed document");
    assert_eq!(
        totals,
        Totals {
            arenas: 2,
            system_bytes: 1_183_744,
            max_system_bytes: 1_183_744,
            fast_bytes: 480,
            rest_bytes: 145_792,
            mmap_count: 1,
            mmap_bytes: 2_097_152,
        }
    );
    // system - fast - rest: the per-heap totals (20000 + 480) are not its.
    assert_eq!(totals.in_use_bytes(), 1_183_744 - 480 - 145_792);
    assert_eq!(totals.free_bytes(), 146_272);
}

#[test]
fn parse_malloc_info_reads_glibc_2_43_totals_without_fastbins() {
    // Captured with malloc_info(0, stdout) using the Ubuntu 26.04 runner's
    // libc6 package (2.43-2ubuntu2.7).
    let xml = include_str!("fixtures/malloc-info-glibc-2.43.xml");
    let totals = parse_malloc_info(xml).expect("glibc 2.43 process totals");
    assert_eq!(
        totals,
        Totals {
            arenas: 1,
            system_bytes: 139_264,
            max_system_bytes: 139_264,
            fast_bytes: 0,
            rest_bytes: 135_152,
            mmap_count: 0,
            mmap_bytes: 0,
        }
    );
    assert_eq!(totals.in_use_bytes(), 4_112);
    assert_eq!(totals.free_bytes(), 135_152);
}

#[test]
fn parse_malloc_info_rejects_an_unreadable_fastbin_size() {
    let xml = FIXTURE.replace("size=\"480\"", "size=\"invalid\"");
    assert_eq!(parse_malloc_info(&xml), None);
}

#[test]
fn parse_malloc_info_rejects_a_document_without_a_closed_heap() {
    assert_eq!(parse_malloc_info("<malloc version=\"1\">\n<heap nr=\"0\">\n"), None);
    assert_eq!(parse_malloc_info(""), None);
}

#[test]
fn parse_malloc_info_rejects_a_document_missing_a_process_field() {
    let heaps = "<heap nr=\"0\">\n</heap>\n<total type=\"fast\" count=\"0\" size=\"0\"/>\n";
    assert_eq!(parse_malloc_info(heaps), None);
}

fn mib(n: u64) -> u64 {
    n * 1024 * 1024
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

#[test]
fn retained_is_resident_allocator_memory_minus_the_live_heap() {
    let totals = parse_malloc_info(FIXTURE).unwrap();
    let heaps = procfs::HeapBreakdown {
        heap_regions: 2,
        full_regions: 1,
        committed_kb: 66_560,
        rss_kb: 66_048,
        main_heap_rss_kb: 41_080,
        stacks_rss_kb: 120,
        other_anon_rss_kb: 256,
        file_rss_kb: 1_000,
    };
    let snap = Snapshot {
        rss_kb: 107_504,
        anon_kb: 106_504,
        threads: Some(7),
        totals: Some(totals),
        heaps: Some(heaps),
    };
    // (66048 + 41080) - 1037472/1024 = 107128 - 1013
    assert_eq!(snap.retained_kb(), Some(106_115));
    let line = snap.log_line("startup");
    assert!(
        line.starts_with(
            "allocator: site=startup rss_kb=107504 anon_kb=106504 threads=7 arenas=2 "
        ),
        "{line}"
    );
    assert!(
        line.contains("in_use_kb=1013 free_kb=142 system_kb=1156 mmap_kb=2048 retained_kb=106115"),
        "{line}"
    );
    assert!(
        line.contains("heap_regions=2 full_regions=1 heap_committed_kb=66560 heap_rss_kb=66048 "),
        "{line}"
    );
    assert!(line.contains("main_heap_rss_kb=41080 other_anon_rss_kb=256"), "{line}");
}

#[test]
fn a_snapshot_without_counters_reports_na_instead_of_a_number() {
    let snap = Snapshot {
        rss_kb: 10,
        anon_kb: 4,
        threads: None,
        totals: None,
        heaps: None,
    };
    let line = snap.log_line("probe");
    assert_eq!(
        line,
        "allocator: site=probe rss_kb=10 anon_kb=4 threads=NA arenas=NA in_use_kb=NA free_kb=NA \
         system_kb=NA mmap_kb=NA retained_kb=NA heap_regions=NA full_regions=NA heap_committed_kb=NA \
         heap_rss_kb=NA main_heap_rss_kb=NA other_anon_rss_kb=NA"
    );
    assert_eq!(snap.retained_kb(), None);
}

#[test]
fn the_pin_is_on_unless_the_env_says_otherwise() {
    assert!(pin_enabled(None));
    assert!(pin_enabled(Some("1")));
    assert!(pin_enabled(Some("yes")));
    for off in ["0", "false", "OFF", " no "] {
        assert!(!pin_enabled(Some(off)), "{off}");
    }
}

#[test]
fn the_monitor_takes_its_cadence_from_the_env_and_zero_disables_it() {
    let default = Some(DEFAULT_MONITOR_INTERVAL);
    assert_eq!(monitor_interval(None), default);
    assert_eq!(monitor_interval(Some("soon")), default);
    assert_eq!(monitor_interval(Some("0")), None);
    assert_eq!(monitor_interval(Some(" 90 ")), Some(Duration::from_secs(90)));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn glibc_totals() -> Totals {
    let xml = malloc_info_xml().expect("malloc_info works on glibc");
    parse_malloc_info(&xml)
        .unwrap_or_else(|| panic!("unrecognized malloc_info from glibc {}:\n{xml}", libc_version()))
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn the_counters_cover_chunks_the_program_still_holds() {
    let before = glibc_totals();
    // 200 x 100 KiB: every chunk is under the 128 KiB threshold, so they all
    // come from arenas and stay live for the whole assertion.
    let held: Vec<Box<[u8; 102_400]>> = (0..200).map(|_| Box::new([7u8; 102_400])).collect();
    let after = glibc_totals();
    let grown = after.in_use_bytes().saturating_sub(before.in_use_bytes());
    assert!(grown >= 16 * 1024 * 1024, "in-use grew by {grown} bytes");
    drop(held);
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn the_pin_keeps_a_large_allocation_mmapped_after_a_larger_one_was_freed() {
    assert!(pin_glibc_thresholds());
    // Freeing this mmapped chunk is what raises a dynamic threshold to 2 MiB.
    drop(vec![0u8; 2 << 20]);
    let before = glibc_totals();
    let one_mib = vec![0u8; 1 << 20];
    let after = glibc_totals();
    assert!(
        after.mmap_bytes >= before.mmap_bytes + (1 << 20),
        "1 MiB came from an arena: mmap {} -> {}",
        before.mmap_bytes,
        after.mmap_bytes
    );
    drop(one_mib);
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn the_live_totals_parse_from_real_glibc() {
    let totals = glibc_totals();
    assert!(totals.arenas >= 1);
    assert!(totals.system_bytes >= totals.free_bytes());
    assert!(totals.max_system_bytes >= totals.system_bytes);
    assert!(libc_version()
        .split('.')
        .all(|part| part.parse::<u32>().is_ok()));
}

/// The regression workload for #16591: child processes drained through
/// `proc_exec::run_bounded` on blocking threads, the way the daemon runs its
/// `git` and `gh` children, with each output copied and scanned the way its
/// callers do. It prints an `allocator:` line at the start and every twelfth
/// of the run, so `in_use_kb` and `retained_kb` can be followed against the
/// iteration count under any allocator policy.
///
/// `LOOM_ALLOCATOR_REPLAY_ITERS` scales the run (default 2000, about 20 s);
/// `LOOM_ALLOCATOR_REPLAY_PIN=0` leaves glibc's thresholds dynamic.
#[test]
#[ignore = "long-running allocator regression workload (#16591); run explicitly with --ignored"]
fn replay_run_bounded_churn() {
    let iters: usize = std::env::var("LOOM_ALLOCATOR_REPLAY_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000);
    let pin = pin_enabled(std::env::var("LOOM_ALLOCATOR_REPLAY_PIN").ok().as_deref());
    if pin {
        assert!(pin_glibc_thresholds());
    }
    eprintln!("replay: iters={iters} pin={pin} libc={}", libc_version());
    eprintln!("{}", snapshot(std::process::id()).log_line("replay_start"));
    let report_every = (iters / 12).max(1);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                tokio::spawn(async move {
                    let mut state = 0x2545_f491_4f6c_dd1du64;
                    for i in 0..iters {
                        // xorshift: 1 KiB..192 KiB, every 40th output up to 3 MiB.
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
                        if i % report_every == 0 {
                            eprintln!("{}", snapshot(std::process::id()).log_line("replay"));
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.await.unwrap();
        }
    });
    eprintln!("{}", snapshot(std::process::id()).log_line("replay_end"));
}

fn one_child_output(bytes: usize) -> usize {
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", &format!("head -c {bytes} /dev/zero | tr '\\0' x")]);
    let output = crate::proc_exec::run_bounded(cmd, Duration::from_secs(60))
        .expect("the child starts")
        .output()
        .expect("it exits before the deadline");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(text.len(), bytes);
    text.len() + output.stderr.len()
}
