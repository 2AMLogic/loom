use super::*;

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn default_config_is_five_seconds_with_stated_time_constants() {
    assert_eq!(HostStatusConfig::default().interval, Duration::from_secs(5));
    // The constants live in the signal table, and every filtered gauge name
    // states its own.
    for s in SIGNALS {
        assert!(
            s.filtered_name.ends_with(&format!("_ewma_{}s", s.tau_secs)),
            "{} must state tau {}",
            s.filtered_name,
            s.tau_secs
        );
    }
    assert_eq!(HostStatusConfig::tau_secs("cpu_utilisation"), Some(30));
    assert_eq!(HostStatusConfig::tau_secs("swap_used_bytes"), Some(60));
    assert_eq!(HostStatusConfig::tau_secs("vol_free_bytes"), Some(300));
    assert_eq!(HostStatusConfig::tau_secs("nope"), None);
}

#[test]
fn ewma_step_response_follows_one_minus_exp() {
    let tau = 30.0;
    let mut f = Ewma::default();
    assert!(approx(f.update(Some(0.0), 0.0, tau).unwrap(), 0.0), "first reading seeds");
    // Step to 1.0; after one time constant the output is 1 - 1/e of the way.
    let y = f.update(Some(1.0), tau, tau).unwrap();
    assert!(approx(y, 1.0 - (-1.0f64).exp()), "got {y}");
    // Five-second ticks converge monotonically toward the step and never overshoot.
    let mut f = Ewma::default();
    f.update(Some(0.0), 0.0, tau);
    let mut last = 0.0;
    for i in 1..=60 {
        let y = f.update(Some(1.0), f64::from(i) * 5.0, tau).unwrap();
        assert!(y > last && y < 1.0 + 1e-12);
        last = y;
    }
    assert!(last > 0.99);
}

#[test]
fn ewma_absent_reading_is_absent_and_keeps_state() {
    let mut f = Ewma::default();
    f.update(Some(10.0), 0.0, 30.0);
    assert_eq!(f.update(None, 5.0, 30.0), None);
    assert_eq!(f.update(Some(f64::NAN), 10.0, 30.0), None);
    // State was not pulled toward zero: the next reading blends with 10.0.
    let y = f.update(Some(10.0), 15.0, 30.0).unwrap();
    assert!(approx(y, 10.0));
}

#[test]
fn ewma_reseeds_after_long_silence() {
    let mut f = Ewma::default();
    f.update(Some(100.0), 0.0, 10.0);
    let y = f.update(Some(1.0), 1000.0, 10.0).unwrap();
    assert!(approx(y, 1.0), "state older than {RESEED_TAUS} taus is dropped");
}

fn readings() -> Readings {
    Readings {
        cpu: Some(CpuCounters {
            idle: 100,
            total: 200,
        }),
        load_per_core: Some(0.5),
        mem_used_bytes: Some(4_000),
        mem_available_bytes: Some(6_000),
        mem_pressure_grade: Some(0),
        swap_used_bytes: Some(0),
        disk: Some(DiskCounters {
            read_bytes: 0,
            write_bytes: 0,
            io_ms_max: 0,
        }),
        net: Some(NetCounters {
            rx_bytes: 0,
            tx_bytes: 0,
        }),
        volume_free_bytes: Some(1_000_000),
        gpu: None,
        daemon_rss_bytes: None,
        daemon_threads: None,
        user_slice_tasks: None,
        daemon_unit_pids_current: None,
        daemon_unit_pids_max: None,
        daemon_unit_pids_events_max: None,
        cpu_package_energy: None,
    }
}

#[test]
fn parse_nvidia_smi_aggregates_max_util_and_summed_memory() {
    let g = parse_nvidia_smi("30, 1000, 16000\n80, 2000, 16000\n").unwrap();
    assert!(approx(g.utilisation, 0.8));
    assert_eq!(g.mem_used_bytes, 3000 * 1024 * 1024);
    assert_eq!(g.mem_total_bytes, 32000 * 1024 * 1024);
}

#[test]
fn parse_nvidia_smi_skips_na_rows_and_empty_is_absent() {
    let g = parse_nvidia_smi("[N/A], 1000, 16000\n10, 500, 8000\n").unwrap();
    assert!(approx(g.utilisation, 0.1));
    assert_eq!(g.mem_total_bytes, 8000 * 1024 * 1024);
    assert_eq!(parse_nvidia_smi(""), None);
    assert_eq!(parse_nvidia_smi("[N/A], [N/A], [N/A]\n"), None);
}

#[test]
fn gpu_signals_present_only_when_read_and_absent_never_zero() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let r = s.step(&readings(), 0.0);
    for k in [
        "gpu_utilisation",
        "gpu_mem_used_bytes",
        "gpu_mem_total_bytes",
    ] {
        assert!(!r.raw.contains_key(k) && !r.filtered.contains_key(k), "{k}");
    }
    let mut with = readings();
    with.gpu = Some(GpuReadings {
        utilisation: 0.5,
        mem_used_bytes: 10,
        mem_total_bytes: 100,
    });
    let r = s.step(&with, 5.0);
    assert!(approx(r.raw["gpu_utilisation"], 0.5));
    assert!(r.filtered.contains_key("gpu_mem_used_bytes"));
    // A later tick without a GPU reading drops the keys instead of emitting 0.
    let r = s.step(&readings(), 10.0);
    assert!(!r.raw.contains_key("gpu_utilisation"));
    assert!(!r.filtered.contains_key("gpu_utilisation"));
}

#[test]
fn first_tick_has_no_rates_and_seeds_instantaneous_filters() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let r = s.step(&readings(), 0.0);
    for rate in [
        "cpu_utilisation",
        "disk_io_busy",
        "net_rx_bytes_per_sec",
        "disk_read_bytes_per_sec",
    ] {
        assert!(!r.raw.contains_key(rate), "{rate} needs two samples");
        assert!(!r.filtered.contains_key(rate));
    }
    assert!(approx(r.raw["cpu_load_per_core"], 0.5));
    assert!(approx(r.filtered["mem_used_bytes"], 4_000.0));
    assert_eq!(r.volumes.len(), 1);
    assert!(!r.volumes[0].raw.contains_key("vol_fill_rate_bytes_per_sec"));
}

#[test]
fn second_tick_derives_rates_from_counter_deltas() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    s.step(&readings(), 0.0);
    let mut b = readings();
    b.cpu = Some(CpuCounters {
        idle: 150,
        total: 300,
    });
    b.disk = Some(DiskCounters {
        read_bytes: 5_000,
        write_bytes: 10_000,
        io_ms_max: 2_500,
    });
    b.net = Some(NetCounters {
        rx_bytes: 500,
        tx_bytes: 50,
    });
    b.volume_free_bytes = Some(999_000);
    let r = s.step(&b, 5.0);
    assert!(approx(r.raw["cpu_utilisation"], 0.5));
    assert!(approx(r.raw["disk_read_bytes_per_sec"], 1_000.0));
    assert!(approx(r.raw["disk_write_bytes_per_sec"], 2_000.0));
    assert!(approx(r.raw["disk_io_busy"], 0.5));
    assert!(approx(r.raw["net_rx_bytes_per_sec"], 100.0));
    assert!(approx(r.raw["net_tx_bytes_per_sec"], 10.0));
    let v = &r.volumes[0];
    assert!(approx(v.raw["vol_fill_rate_bytes_per_sec"], 200.0));
    assert!(approx(v.raw["vol_time_to_full_secs"], 999_000.0 / 200.0));
    assert!(v.filtered.contains_key("vol_time_to_full_secs"));
}

#[test]
fn a_failed_reading_is_absent_never_zero() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    s.step(&readings(), 0.0);
    let r = s.step(&Readings::default(), 5.0);
    assert!(r.raw.is_empty(), "nothing readable: {:?}", r.raw);
    assert!(r.filtered.is_empty());
    assert!(r.volumes.is_empty(), "an unreadable volume is not a zero-byte volume");
    // And it recovers: the next full reading is a first tick for the rates
    // (the counters were lost), instantaneous signals are back.
    let r = s.step(&readings(), 10.0);
    assert!(r.raw.contains_key("mem_used_bytes"));
    assert!(!r.raw.contains_key("cpu_utilisation"));
}

// ---- #16592: the daemon's own resident set size ----

#[test]
fn parse_vm_rss_converts_the_current_kib_value_to_bytes() {
    let status = "\
Name:\tloom-daemon
VmHWM:\t   2048 kB
VmRSS:\t  1536 kB
RssAnon:\t   512 kB
RssFile:\t  1024 kB
";
    assert_eq!(parse_vm_rss_bytes(status), Some(1536 * 1024));
}

#[test]
fn parse_vm_rss_is_absent_for_malformed_input_and_never_reads_another_line() {
    // No `VmRSS` line at all: an empty read, or a zombie's status.
    assert_eq!(parse_vm_rss_bytes(""), None);
    // The lifetime peak (`VmHWM`) and the anon/file split are other lines:
    // neither stands in for the current RSS.
    assert_eq!(parse_vm_rss_bytes("VmHWM:\t  2048 kB\nRssAnon:\t  512 kB\n"), None);
    for malformed in [
        "VmRSS:\n",
        "VmRSS:\t  abc kB\n",
        "VmRSS:\t  -1 kB\n",
        "VmRSS:\t  1.5 kB\n",
        "VmRSS:\t  1536\n",
        "VmRSS:\t  1536 MB\n",
    ] {
        assert_eq!(parse_vm_rss_bytes(malformed), None, "{malformed:?}");
    }
}

#[test]
fn parse_vm_rss_overflow_is_absent_not_wrapped() {
    // 2^54 KiB is 2^64 bytes: one past what a `u64` byte count holds.
    assert_eq!(parse_vm_rss_bytes("VmRSS:\t 18014398509481984 kB\n"), None);
    assert_eq!(parse_vm_rss_bytes(&format!("VmRSS:\t {} kB\n", u64::MAX)), None);
    // The largest value that fits converts exactly.
    let max_kib = u64::MAX / 1024;
    assert_eq!(parse_vm_rss_bytes(&format!("VmRSS:\t {max_kib} kB\n")), Some(max_kib * 1024));
}

#[test]
fn current_rss_bytes_reads_the_calling_process_and_read_os_carries_it() {
    let rss = current_rss_bytes();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let rss = rss.expect("a live process can read its own resident set size");
        assert!(rss >= 4096, "a running process has at least one page resident: {rss}");
        if let Some(total) = crate::host_pressure::mem_total_bytes() {
            assert!(rss < total, "a process's RSS is below the host's memory: {rss} >= {total}");
        }
        // The host-status tick reads it through `read_os`, on Linux and macOS alike.
        let readings = read_os(Path::new("/nonexistent/loom"));
        assert!(readings.daemon_rss_bytes.is_some(), "read_os must carry the RSS read");
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        assert_eq!(rss, None, "an unsupported platform is honestly absent");
        assert_eq!(read_os(Path::new("/nonexistent/loom")).daemon_rss_bytes, None);
    }
}

#[test]
fn daemon_rss_is_carried_as_read_and_a_failed_read_is_a_missing_point() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let mut high = readings();
    high.daemon_rss_bytes = Some(8_000_000);
    let r = s.step(&high, 0.0);
    assert_eq!(r.daemon_rss_bytes, Some(8_000_000));

    // The read failed: nothing is held over, smoothed or zeroed.
    let r = s.step(&readings(), 5.0);
    assert_eq!(r.daemon_rss_bytes, None);
    // ...while every other host signal is sampled as usual.
    assert!(approx(r.raw["mem_used_bytes"], 4_000.0));
    assert!(r.filtered.contains_key("cpu_load_per_core"));
    assert_eq!(r.volumes.len(), 1);

    // The next successful read recovers, and a lower value is reported as it
    // is: the current RSS, not a peak.
    let mut low = readings();
    low.daemon_rss_bytes = Some(4_000_000);
    let r = s.step(&low, 10.0);
    assert_eq!(r.daemon_rss_bytes, Some(4_000_000));
    // Not a table signal, so it has no raw or filtered map entry.
    assert!(
        !r.raw.contains_key("daemon_rss_bytes") && !r.filtered.contains_key("daemon_rss_bytes"),
        "{:?}",
        r.raw.keys().collect::<Vec<_>>()
    );
}

#[test]
fn a_pre_change_record_decodes_with_rss_absent_and_an_unread_rss_is_omitted() {
    let pre_change = r#"{
        "captured_at": "2026-12-03T01:00:00Z",
        "interval_secs": 5,
        "raw": {"mem_used_bytes": 4000.0},
        "filtered": {"mem_used_bytes": 4000.0},
        "volumes": []
    }"#;
    let r: HostStatusRecord = serde_json::from_str(pre_change).unwrap();
    assert_eq!(r.daemon_rss_bytes, None);

    // A tick whose read failed serialises exactly as a pre-change record.
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let unread = serde_json::to_value(s.step(&readings(), 0.0)).unwrap();
    assert!(unread.get("daemon_rss_bytes").is_none(), "{unread}");
    // A read one carries its exact byte count.
    let mut read = readings();
    read.daemon_rss_bytes = Some(1_048_576);
    let value = serde_json::to_value(s.step(&read, 5.0)).unwrap();
    assert_eq!(value["daemon_rss_bytes"], serde_json::json!(1_048_576));
    let back: HostStatusRecord = serde_json::from_value(value).unwrap();
    assert_eq!(back.daemon_rss_bytes, Some(1_048_576));
}

// ---- #17313: the daemon's threads and its user slice's tasks ----

#[test]
fn parse_threads_reads_the_thread_count_line_of_a_status_body() {
    let status = "\
Name:\tloom-daemon
Umask:\t0002
State:\tS (sleeping)
Pid:\t2294087
PPid:\t2362
Threads:\t55
SigPnd:\t0000000000000000
";
    assert_eq!(parse_threads(status), Some(55));
    // A count of one is a reading, not a stand-in for absence.
    assert_eq!(parse_threads("Threads:\t1\n"), Some(1));
}

#[test]
fn parse_threads_is_absent_for_malformed_input_and_never_reads_another_line() {
    // No `Threads` line at all: an empty read.
    assert_eq!(parse_threads(""), None);
    // Other count lines of the same body stand in for nothing.
    assert_eq!(parse_threads("SigQ:\t0/7620\nCpus_allowed:\t0-31\nMems_allowed:\t0\n"), None);
    for malformed in [
        "Threads:\n",
        "Threads:\tabsent\n",
        "Threads:\t-1\n",
        "Threads:\t1.5\n",
        "Threads:\t55 threads\n",
    ] {
        assert_eq!(parse_threads(malformed), None, "{malformed:?}");
    }
    // Larger than a `u64` is absent, not wrapped.
    let overflow = format!("Threads:\t{}\n", u128::from(u64::MAX) + 1);
    assert_eq!(parse_threads(&overflow), None);
    let max = u64::MAX;
    assert_eq!(parse_threads(&format!("Threads:\t{max}\n")), Some(u64::MAX));
}

#[test]
fn current_threads_reads_the_calling_process_and_read_os_carries_it() {
    let threads = current_threads();
    #[cfg(target_os = "linux")]
    {
        // The count is this process's own, and a process has its calling
        // thread: at the least it is one, never zero or absent.
        assert!(threads.is_some_and(|threads| threads >= 1), "{threads:?}");
        let readings = read_os(Path::new("/nonexistent/loom"));
        assert!(readings.daemon_threads.is_some(), "read_os must carry the thread read");
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(threads, None, "a platform without /proc is honestly absent");
        assert_eq!(read_os(Path::new("/nonexistent/loom")).daemon_threads, None);
    }
}

#[test]
fn a_pids_current_body_is_one_count_and_anything_else_is_absent() {
    assert_eq!(parse_pids_current("523\n"), Some(523));
    assert_eq!(parse_pids_current("0\n"), Some(0), "an empty cgroup reads zero: a real count");
    for malformed in [
        "",
        "max\n",
        "523 tasks\n",
        "-1\n",
        "1.5\n",
        "18446744073709551616\n",
    ] {
        assert_eq!(parse_pids_current(malformed), None, "{malformed:?}");
    }
}

#[test]
fn user_slice_tasks_reads_the_invoking_users_slice_and_is_absent_without_the_file() {
    let cgroup_root = tempfile::tempdir().unwrap();
    let slice = user_slice_dir_in(cgroup_root.path(), 1000);
    assert_eq!(
        slice,
        cgroup_root
            .path()
            .join("user.slice")
            .join("user-1000.slice"),
        "dashes in a slice name encode its parent chain (systemd.slice(5))"
    );
    // No file yet: absent, never zero.
    assert_eq!(read_pids_current(&slice), None);

    std::fs::create_dir_all(&slice).unwrap();
    std::fs::write(slice.join("pids.current"), "142057\n").unwrap();
    assert_eq!(read_pids_current(&slice), Some(142_057));
    // `max` is what `pids.max` reads like; it is not a current count.
    std::fs::write(slice.join("pids.current"), "max").unwrap();
    assert_eq!(read_pids_current(&slice), None);

    // The real slice of the user running the test: read when cgroup v2 mounts
    // it, honestly absent otherwise (never a zero).
    let live = user_slice_tasks();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let mounted = user_slice_dir_in(Path::new("/sys/fs/cgroup"), uid)
            .join("pids.current")
            .exists();
        if mounted {
            // Mounted and readable: a count, whatever its size. A slice with
            // nothing charged to it reads `0`, which is a reading too — the
            // test process is not necessarily charged to its own user's slice.
            assert!(live.is_some(), "a readable user slice reports its task count: {live:?}");
        } else {
            assert_eq!(live, None);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(live, None, "a platform without cgroup v2 is honestly absent");
    }
}

#[test]
fn task_counts_are_carried_as_read_and_a_failed_read_is_a_missing_point() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let mut high = readings();
    high.daemon_threads = Some(87);
    high.user_slice_tasks = Some(561);
    let r = s.step(&high, 0.0);
    assert_eq!(r.daemon_threads, Some(87));
    assert_eq!(r.user_slice_tasks, Some(561));

    // A read that failed is nothing held over, smoothed or zeroed, while
    // every other host signal is sampled as usual.
    let r = s.step(&readings(), 5.0);
    assert_eq!(r.daemon_threads, None);
    assert_eq!(r.user_slice_tasks, None);
    assert!(approx(r.raw["mem_used_bytes"], 4_000.0));
    assert!(r.filtered.contains_key("cpu_load_per_core"));

    // The next read recovers, lower or higher, and a later low value is not a
    // peak: it is the count as read.
    let mut low = readings();
    low.daemon_threads = Some(55);
    low.user_slice_tasks = Some(444);
    let r = s.step(&low, 10.0);
    assert_eq!(r.daemon_threads, Some(55));
    assert_eq!(r.user_slice_tasks, Some(444));
    // Not table signals, so neither has a raw or filtered map entry.
    for key in ["daemon_threads", "user_slice_tasks"] {
        assert!(
            !r.raw.contains_key(key) && !r.filtered.contains_key(key),
            "{key}: {:?}",
            r.raw.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
fn a_pre_change_record_decodes_without_task_counts_and_an_unread_one_is_omitted() {
    let pre_change = r#"{
        "captured_at": "2026-12-03T01:00:00Z",
        "interval_secs": 5,
        "raw": {"mem_used_bytes": 4000.0},
        "filtered": {"mem_used_bytes": 4000.0},
        "volumes": []
    }"#;
    let r: HostStatusRecord = serde_json::from_str(pre_change).unwrap();
    assert_eq!(r.daemon_threads, None);
    assert_eq!(r.user_slice_tasks, None);

    // A tick whose reads failed serialises exactly as a pre-change record.
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let unread = serde_json::to_value(s.step(&readings(), 0.0)).unwrap();
    assert!(unread.get("daemon_threads").is_none(), "{unread}");
    assert!(unread.get("user_slice_tasks").is_none(), "{unread}");
    // A read tick carries its exact counts.
    let mut read = readings();
    read.daemon_threads = Some(87);
    read.user_slice_tasks = Some(561);
    let value = serde_json::to_value(s.step(&read, 5.0)).unwrap();
    assert_eq!(value["daemon_threads"], serde_json::json!(87));
    assert_eq!(value["user_slice_tasks"], serde_json::json!(561));
    let back: HostStatusRecord = serde_json::from_value(value).unwrap();
    assert_eq!(back.daemon_threads, Some(87));
    assert_eq!(back.user_slice_tasks, Some(561));
}

// ---- #17325: the daemon unit's own cgroup pids counters ----

#[test]
fn own_cgroup_path_is_the_v2_entry_and_only_a_plain_descending_path() {
    let crew = "0::/app.slice/loom-daemon.service\n";
    assert_eq!(
        parse_own_cgroup_path(crew),
        Some(PathBuf::from("app.slice/loom-daemon.service"))
    );
    // A hybrid host lists v1 controllers too; only the `0::` entry counts.
    let hybrid = "12:pids:/system.slice/x\n0::/user.slice/user-1000.slice/session-3.scope\n";
    assert_eq!(
        parse_own_cgroup_path(hybrid),
        Some(PathBuf::from("user.slice/user-1000.slice/session-3.scope"))
    );
    // Pure v1: no entry, so nothing to read.
    assert_eq!(parse_own_cgroup_path("4:pids:/foo\n"), None);
    // A private cgroup namespace shows its own root as `/`: the empty path,
    // which joins to the root of the mount — whichever cgroup the runtime
    // mounted there (`daemon_unit_pids`).
    assert_eq!(parse_own_cgroup_path("0::/\n"), Some(PathBuf::new()));
    // A cgroup outside the namespace root is spelled with `..`: it cannot be
    // joined to the mount, so it is not guessed at.
    assert_eq!(parse_own_cgroup_path("0::/../../other.slice\n"), None);
    assert_eq!(parse_own_cgroup_path(""), None);
}

#[test]
fn pids_max_and_events_are_numbers_or_absent_never_zero() {
    assert_eq!(parse_pids_events_max("max 8245\n"), Some(8245));
    assert_eq!(parse_pids_events_max("max 0\n"), Some(0));
    assert_eq!(parse_pids_events_max("other 3\nmax 7\n"), Some(7));
    for bad in ["", "max\n", "max x\n", "max -1\n", "peak 5\n"] {
        assert_eq!(parse_pids_events_max(bad), None, "{bad:?}");
    }

    let dir = tempfile::tempdir().unwrap();
    // Nothing there: every counter is absent.
    assert_eq!(read_cgroup_pids(dir.path()), CgroupPids::default());

    std::fs::write(dir.path().join("pids.current"), "561\n").unwrap();
    std::fs::write(dir.path().join("pids.max"), "70282\n").unwrap();
    std::fs::write(dir.path().join("pids.events"), "max 8245\n").unwrap();
    assert_eq!(
        read_cgroup_pids(dir.path()),
        CgroupPids {
            current: Some(561),
            max: Some(70_282),
            events_max: Some(8245),
        }
    );

    // Unlimited reads `max`: not a number, so absent. The others still read.
    std::fs::write(dir.path().join("pids.max"), "max\n").unwrap();
    let unlimited = read_cgroup_pids(dir.path());
    assert_eq!(unlimited.max, None);
    assert_eq!(unlimited.current, Some(561));
    assert_eq!(unlimited.events_max, Some(8245));
}

#[test]
fn daemon_unit_pids_is_never_a_fabricated_zero() {
    // Whatever cgroup the test runs in: either a real reading or absent.
    let live = daemon_unit_pids();
    #[cfg(not(target_os = "linux"))]
    assert_eq!(live, CgroupPids::default());
    #[cfg(target_os = "linux")]
    if let Some(rel) = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|b| parse_own_cgroup_path(&b))
    {
        let dir = Path::new("/sys/fs/cgroup").join(rel);
        let reread = read_cgroup_pids(&dir);
        assert_eq!(live.max, reread.max);
        assert_eq!(live.events_max, reread.events_max);

        // pids.current is a live task count and can change between reads.
        assert_eq!(live.current.is_some(), reread.current.is_some());
        if let Some(current) = live.current {
            assert!(current > 0);
        }
    } else {
        assert_eq!(live, CgroupPids::default());
    }
}

#[test]
fn unit_pids_ride_the_record_as_read_and_each_failed_read_is_its_own_gap() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let mut pinned = readings();
    pinned.daemon_unit_pids_current = Some(70_282);
    pinned.daemon_unit_pids_max = Some(70_282);
    pinned.daemon_unit_pids_events_max = Some(8245);
    let r = s.step(&pinned, 0.0);
    assert_eq!(r.daemon_unit_pids_current, Some(70_282));
    assert_eq!(r.daemon_unit_pids_max, Some(70_282));
    assert_eq!(r.daemon_unit_pids_events_max, Some(8245));

    // An unlimited unit: current and events still flow, the limit is a gap.
    let mut unlimited = readings();
    unlimited.daemon_unit_pids_current = Some(444);
    unlimited.daemon_unit_pids_events_max = Some(0);
    let value = serde_json::to_value(s.step(&unlimited, 5.0)).unwrap();
    assert_eq!(value["daemon_unit_pids_current"], serde_json::json!(444));
    assert_eq!(value["daemon_unit_pids_events_max"], serde_json::json!(0));
    assert!(value.get("daemon_unit_pids_max").is_none(), "{value}");

    // A pre-change record decodes with all three absent.
    let pre_change = r#"{
        "captured_at": "2026-12-03T01:00:00Z",
        "interval_secs": 5,
        "raw": {}, "filtered": {}, "volumes": []
    }"#;
    let r: HostStatusRecord = serde_json::from_str(pre_change).unwrap();
    assert_eq!(r.daemon_unit_pids_current, None);
    assert_eq!(r.daemon_unit_pids_max, None);
    assert_eq!(r.daemon_unit_pids_events_max, None);
}

// ---- #17238: CPU package energy ----

/// One host's `max_energy_range_uj`: a 32-bit counter of ~15 µJ units, about
/// 65.5 kJ, so it wraps every few minutes at server power.
const RANGE: u64 = 65_532_610_987;

fn zone(energy_uj: u64, max_energy_range_uj: u64) -> PackageEnergy {
    PackageEnergy {
        energy_uj,
        max_energy_range_uj,
    }
}

/// One tick's package readings: `(zone, energy_uj, max_energy_range_uj)`.
fn package_zones(zones: &[(&str, u64, u64)]) -> Option<BTreeMap<String, PackageEnergy>> {
    Some(
        zones
            .iter()
            .map(|(name, energy_uj, max_range)| ((*name).to_string(), zone(*energy_uj, *max_range)))
            .collect(),
    )
}

/// The cumulative joules each tick exported, one per tick at 5 s steps;
/// `None` is a tick that read nothing.
fn energy_series(ticks: &[Option<BTreeMap<String, PackageEnergy>>]) -> Vec<Option<f64>> {
    let mut energy = CpuEnergy::default();
    ticks
        .iter()
        .enumerate()
        .map(|(i, zones)| energy.step(zones.as_ref(), i as f64 * 5.0))
        .collect()
}

#[test]
fn first_read_exports_each_package_counter_once_and_an_unreadable_tick_is_no_point() {
    let series = energy_series(&[
        package_zones(&[
            ("intel-rapl:0", 1_000_000, RANGE),
            ("intel-rapl:1", 2_500_000, RANGE),
        ]),
        None,
    ]);
    // The counters as read, 1 J and 2.5 J: neither a zero baseline nor deferred.
    assert_eq!(series, vec![Some(3.5), None]);
    // Nothing readable is not a reading of zero, whatever shape it arrives in.
    let mut energy = CpuEnergy::default();
    assert_eq!(energy.step(None, 0.0), None);
    assert_eq!(energy.step(Some(&BTreeMap::new()), 0.0), None);
}

#[test]
fn each_tick_adds_what_every_package_consumed_and_the_total_only_grows() {
    let series = energy_series(&[
        package_zones(&[
            ("intel-rapl:0", 1_000_000, RANGE),
            ("intel-rapl:1", 2_000_000, RANGE),
        ]),
        package_zones(&[
            ("intel-rapl:0", 1_500_000, RANGE),
            ("intel-rapl:1", 3_000_000, RANGE),
        ]),
        package_zones(&[
            ("intel-rapl:0", 1_500_000, RANGE),
            ("intel-rapl:1", 3_000_000, RANGE),
        ]),
        package_zones(&[
            ("intel-rapl:0", 1_750_000, RANGE),
            ("intel-rapl:1", 3_250_000, RANGE),
        ]),
    ]);
    // +0.5 J and +1 J, a tick in which neither counter moved, then +0.25 J each.
    assert_eq!(series, vec![Some(3.0), Some(4.5), Some(4.5), Some(5.0)]);
}

#[test]
fn a_counter_wrap_is_unwrapped_and_the_total_stays_monotonic() {
    // Package 0 is 0.4 J short of its range and wraps to 0.1 J; package 1 does not wrap.
    let series = energy_series(&[
        package_zones(&[
            ("intel-rapl:0", RANGE - 400_000, RANGE),
            ("intel-rapl:1", 5_000_000, RANGE),
        ]),
        package_zones(&[
            ("intel-rapl:0", 100_000, RANGE),
            ("intel-rapl:1", 5_250_000, RANGE),
        ]),
    ]);
    // 0.4 J to the top and 0.1 J past it, plus package 1's 0.25 J: not a drop to 0.1 J.
    assert!(approx(series[1].unwrap() - series[0].unwrap(), 0.75), "{series:?}");
    assert!(series[1] > series[0], "{series:?}");
}

#[test]
fn the_wrap_range_is_the_one_the_zone_reports() {
    // The same two readings unwrap differently under a 20 J range and a 40 J
    // range; over 60 s both are within what a package can have drawn.
    for (range, expected) in [(20_000_000_u64, 0.4), (40_000_000, 20.4)] {
        let mut energy = CpuEnergy::default();
        let first = energy
            .step(package_zones(&[("intel-rapl:0", 19_700_000, range)]).as_ref(), 0.0)
            .unwrap();
        let second = energy
            .step(package_zones(&[("intel-rapl:0", 100_000, range)]).as_ref(), 60.0)
            .unwrap();
        assert!(approx(second - first, expected), "range {range}: {second} after {first}");
    }
}

#[test]
fn a_reset_adds_nothing_and_neither_drops_nor_spikes_the_total() {
    // 2 J into a 65.5 kJ range the counter restarts near zero. Read as a wrap
    // that would be 65.5 kJ in 5 s, 13.1 kW: the interval is skipped instead.
    let series = energy_series(&[
        package_zones(&[("intel-rapl:0", 2_000_000, RANGE)]),
        package_zones(&[("intel-rapl:0", 50_000, RANGE)]),
        package_zones(&[("intel-rapl:0", 60_000, RANGE)]),
    ]);
    assert_eq!(series, vec![Some(2.0), Some(2.0), Some(2.01)]);
}

#[test]
fn a_decrease_is_a_wrap_only_within_what_a_package_can_draw_in_the_interval() {
    let top = RANGE - 5_000_000_000; // 5 kJ short of the top: exactly 1 kW over 5 s
    let run = |from: u64, to: u64, dt: f64| {
        let mut energy = CpuEnergy::default();
        let first = energy.step(package_zones(&[("intel-rapl:0", from, RANGE)]).as_ref(), 0.0);
        let second = energy.step(package_zones(&[("intel-rapl:0", to, RANGE)]).as_ref(), dt);
        (second, first)
    };
    // At the ceiling it is a wrap...
    let (second, first) = run(top, 0, 5.0);
    assert!(approx(second.unwrap() - first.unwrap(), 5_000.0));
    // ...one microjoule past it, or the same wrap over a shorter interval, is a reset.
    for (to, dt) in [(1, 5.0), (0, 4.0)] {
        let (second, first) = run(top, to, dt);
        assert_eq!(second, first, "to {to} over {dt} s");
    }
    // The bound follows the interval: 20 kJ is 4 kW over 5 s and 333 W over 60 s.
    let far = RANGE - 20_000_000_000;
    let (second, first) = run(far, 0, 5.0);
    assert_eq!(second, first);
    let (second, first) = run(far, 0, 60.0);
    assert!(approx(second.unwrap() - first.unwrap(), 20_000.0));
}

#[test]
fn a_gap_is_no_point_and_a_counter_returning_after_one_adds_nothing_for_it() {
    // Before the gap the counter is at 2 J; when it returns it is at 5 J. The
    // 3 J it gained in between are not added: nothing proves it ran on.
    let series = energy_series(&[
        package_zones(&[("intel-rapl:0", 2_000_000, RANGE)]),
        None,
        package_zones(&[("intel-rapl:0", 5_000_000, RANGE)]),
        package_zones(&[("intel-rapl:0", 5_500_000, RANGE)]),
    ]);
    assert_eq!(series, vec![Some(2.0), None, Some(2.0), Some(2.5)]);
}

#[test]
fn a_zone_that_changes_its_range_is_a_new_counter_and_adds_nothing() {
    let series = energy_series(&[
        package_zones(&[("intel-rapl:0", 1_000_000, RANGE)]),
        package_zones(&[("intel-rapl:0", 2_000_000, 2 * RANGE)]),
        package_zones(&[("intel-rapl:0", 2_500_000, 2 * RANGE)]),
    ]);
    assert_eq!(series, vec![Some(1.0), Some(1.0), Some(1.5)]);
}

#[test]
fn a_package_appearing_or_disappearing_never_moves_the_total_by_itself() {
    let series = energy_series(&[
        package_zones(&[("intel-rapl:0", 1_000_000, RANGE)]),
        // A second package appears with 7 J already on it: none of that is added,
        package_zones(&[
            ("intel-rapl:0", 1_250_000, RANGE),
            ("intel-rapl:1", 7_000_000, RANGE),
        ]),
        // only what it draws from then on, and its absence freezes it, never subtracts.
        package_zones(&[
            ("intel-rapl:0", 1_500_000, RANGE),
            ("intel-rapl:1", 7_250_000, RANGE),
        ]),
        package_zones(&[("intel-rapl:0", 1_750_000, RANGE)]),
        package_zones(&[
            ("intel-rapl:0", 2_000_000, RANGE),
            ("intel-rapl:1", 9_000_000, RANGE),
        ]),
        package_zones(&[
            ("intel-rapl:0", 2_250_000, RANGE),
            ("intel-rapl:1", 9_250_000, RANGE),
        ]),
    ]);
    assert_eq!(
        series,
        vec![
            Some(1.0),
            Some(1.25),
            Some(1.75),
            Some(2.0),
            Some(2.25),
            Some(2.75)
        ]
    );
}

#[test]
fn the_documented_window_example_yields_its_mean_and_peak_watts() {
    // One socket sampled 13 times at 5 s: 750 J per interval, then 1200, 600,
    // 900 and 300. Its 45 kJ counter wraps between the 6th and 7th reading.
    let raw = [
        41_000_000_000_u64,
        41_750_000_000,
        42_500_000_000,
        43_250_000_000,
        44_000_000_000,
        44_750_000_000,
        500_000_000,
        1_250_000_000,
        2_000_000_000,
        3_200_000_000,
        3_800_000_000,
        4_700_000_000,
        5_000_000_000,
    ];
    let ticks: Vec<_> = raw
        .iter()
        .map(|energy_uj| package_zones(&[("intel-rapl:0", *energy_uj, 45_000_000_000)]))
        .collect();
    let joules: Vec<f64> = energy_series(&ticks)
        .into_iter()
        .map(|j| j.expect("every tick reads the zone"))
        .collect();
    assert!(joules.windows(2).all(|w| w[1] >= w[0]), "monotonic across the wrap: {joules:?}");
    assert!(approx(joules[0], 41_000.0) && approx(joules[12], 50_000.0), "{joules:?}");
    // Over the stated 60 s window: 9 kJ, and at most 1.2 kJ in one 5 s interval.
    let mean_watts = (joules[12] - joules[0]) / 60.0;
    let peak_interval_watts = joules
        .windows(2)
        .map(|w| (w[1] - w[0]) / 5.0)
        .fold(0.0, f64::max);
    assert!(approx(mean_watts, 150.0), "{mean_watts}");
    assert!(approx(peak_interval_watts, 240.0), "{peak_interval_watts}");
}

#[test]
fn cpu_package_energy_rides_the_record_and_an_unreadable_tick_omits_the_field() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let mut with = readings();
    with.cpu_package_energy = package_zones(&[("intel-rapl:0", 1_000_000, RANGE)]);
    let r = s.step(&with, 0.0);
    assert_eq!(r.cpu_package_energy_joules, Some(1.0));

    // Unreadable: the field is off the record, never 0, while every other
    // host signal is sampled as usual.
    let r = s.step(&readings(), 5.0);
    assert_eq!(r.cpu_package_energy_joules, None);
    assert!(approx(r.raw["mem_used_bytes"], 4_000.0));
    assert!(r.filtered.contains_key("cpu_load_per_core"));
    assert_eq!(r.volumes.len(), 1);

    // It resumes on the held total, not from the counter's own value again.
    let r = s.step(&with, 10.0);
    assert_eq!(r.cpu_package_energy_joules, Some(1.0));
    // Not a table signal: no raw or filtered map entry.
    let key = "cpu_package_energy_joules";
    assert!(!r.raw.contains_key(key) && !r.filtered.contains_key(key));
}

#[test]
fn a_pre_change_record_decodes_with_the_energy_absent_and_an_unread_tick_omits_it() {
    let pre_change = r#"{
        "captured_at": "2026-12-03T01:00:00Z",
        "interval_secs": 5,
        "raw": {"mem_used_bytes": 4000.0},
        "filtered": {"mem_used_bytes": 4000.0},
        "volumes": []
    }"#;
    let r: HostStatusRecord = serde_json::from_str(pre_change).unwrap();
    assert_eq!(r.cpu_package_energy_joules, None);

    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let unread = serde_json::to_value(s.step(&readings(), 0.0)).unwrap();
    assert!(unread.get("cpu_package_energy_joules").is_none(), "{unread}");
    let mut read = readings();
    read.cpu_package_energy = package_zones(&[("intel-rapl:0", 1_000_000, RANGE)]);
    let value = serde_json::to_value(s.step(&read, 5.0)).unwrap();
    assert_eq!(value["cpu_package_energy_joules"], serde_json::json!(1.0));
    let back: HostStatusRecord = serde_json::from_value(value).unwrap();
    assert_eq!(back.cpu_package_energy_joules, Some(1.0));
}

// ---- #17238: reading the Linux powercap zones ----

/// A powercap class directory with one zone per
/// `(name, energy_uj, max_energy_range_uj)`; `"missing"` leaves that file out.
fn powercap_dir(zones: &[(&str, &str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, energy_uj, max_range) in zones {
        let zone = dir.path().join(name);
        std::fs::create_dir_all(&zone).unwrap();
        for (file, body) in [("energy_uj", energy_uj), ("max_energy_range_uj", max_range)] {
            if *body != "missing" {
                std::fs::write(zone.join(file), body).unwrap();
            }
        }
    }
    dir
}

#[test]
fn only_a_top_level_rapl_zone_is_a_package_zone() {
    for name in ["intel-rapl:0", "intel-rapl:1", "intel-rapl:12"] {
        assert!(is_package_zone(name), "{name}");
    }
    for name in [
        "intel-rapl",
        "intel-rapl:",
        "intel-rapl:0:0",
        "intel-rapl:1:2:3",
        "intel-rapl-mmio:0",
        "intel-rapl:a",
        "intel-rapl:0a",
        "psys",
        "",
    ] {
        assert!(!is_package_zone(name), "{name}");
    }
}

#[test]
fn read_package_energy_takes_each_package_once_and_skips_child_domains() {
    // As `/sys/class/powercap` lists them: the controller entry with no
    // attributes, one zone per package, and each package's core, uncore and
    // dram domains, which are parts of a package rather than more packages.
    let dir = powercap_dir(&[
        ("intel-rapl:0", "1111\n", "65532610987\n"),
        ("intel-rapl:0:0", "400\n", "65532610987\n"),
        ("intel-rapl:0:1", "200\n", "65532610987\n"),
        ("intel-rapl:1", "2222\n", "65532610987\n"),
        ("intel-rapl:1:0", "300\n", "65532610987\n"),
        ("intel-rapl-mmio:0", "9999\n", "65532610987\n"),
    ]);
    std::fs::create_dir(dir.path().join("intel-rapl")).unwrap();
    let zones = read_package_energy(dir.path()).unwrap();
    assert_eq!(
        zones.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["intel-rapl:0", "intel-rapl:1"]
    );
    assert_eq!(zones["intel-rapl:0"], zone(1111, 65532610987));
    assert_eq!(zones["intel-rapl:1"], zone(2222, 65532610987));
}

#[test]
fn read_package_energy_is_absent_without_a_readable_package_zone() {
    // An unsupported host: no class directory, an empty one, only the
    // controller entry, or only child domains and another driver's zones.
    assert_eq!(read_package_energy(Path::new("/nonexistent/loom-powercap")), None);
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(read_package_energy(empty.path()), None);
    let dir = powercap_dir(&[]);
    std::fs::create_dir(dir.path().join("intel-rapl")).unwrap();
    assert_eq!(read_package_energy(dir.path()), None);
    let dir = powercap_dir(&[
        ("intel-rapl:0:0", "400\n", "65532610987\n"),
        ("intel-rapl-mmio:0", "9999\n", "65532610987\n"),
    ]);
    assert_eq!(read_package_energy(dir.path()), None);
}

#[test]
fn an_unreadable_package_zone_leaves_the_whole_reading_absent() {
    // A directory where the counter file should be: unreadable to root and
    // user alike, as a mode 0400 file is to the daemon's own user.
    let dir = powercap_dir(&[
        ("intel-rapl:0", "1000\n", "65532610987\n"),
        ("intel-rapl:1", "2\n", "65532610987\n"),
    ]);
    let one = dir.path().join("intel-rapl:1");
    std::fs::remove_file(one.join("energy_uj")).unwrap();
    std::fs::create_dir(one.join("energy_uj")).unwrap();
    // The host's package energy is both packages or no reading: package 0 alone
    // would under-report it.
    assert_eq!(read_package_energy(dir.path()), None);
}

#[test]
fn a_zone_with_a_missing_malformed_or_zero_counter_file_is_unreadable() {
    let good = ("intel-rapl:0", "1000\n", "65532610987\n");
    for (energy_uj, max_range) in [
        ("missing", "65532610987\n"),
        ("1000\n", "missing"),
        ("", "65532610987\n"),
        ("abc\n", "65532610987\n"),
        ("-1\n", "65532610987\n"),
        ("1.5\n", "65532610987\n"),
        ("1000 1000\n", "65532610987\n"),
        ("18446744073709551616\n", "65532610987\n"),
        ("1000\n", "0\n"),
        ("1000\n", "abc\n"),
    ] {
        let dir = powercap_dir(&[good, ("intel-rapl:1", energy_uj, max_range)]);
        assert_eq!(read_package_energy(dir.path()), None, "{energy_uj:?} / {max_range:?}");
    }
    // Surrounding whitespace and a missing trailing newline are fine, and the
    // largest `u64` is still a counter.
    let dir = powercap_dir(&[
        ("intel-rapl:0", " 1000 \n", "65532610987\n"),
        ("intel-rapl:1", "18446744073709551615", "18446744073709551615\n"),
    ]);
    assert_eq!(
        read_package_energy(dir.path()),
        Some(BTreeMap::from([
            ("intel-rapl:0".to_string(), zone(1000, 65532610987)),
            ("intel-rapl:1".to_string(), zone(u64::MAX, u64::MAX)),
        ]))
    );
}

#[test]
fn read_os_carries_this_host_s_packages_exactly_when_every_one_is_readable() {
    #[cfg(target_os = "linux")]
    {
        // The oracle reads the same files: a top-level zone counts as readable
        // when both of its counters parse. The counter itself moves between
        // the two reads, so only which zones are read and their ranges compare.
        let class = Path::new("/sys/class/powercap");
        let listed: Vec<String> = std::fs::read_dir(class)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|name| is_package_zone(name))
                    .collect()
            })
            .unwrap_or_default();
        let mut ranges = BTreeMap::new();
        for name in &listed {
            let read = |file: &str| std::fs::read_to_string(class.join(name).join(file)).ok();
            let readable = matches!(
                (read("energy_uj"), read("max_energy_range_uj")),
                (Some(e), Some(r)) if e.trim().parse::<u64>().is_ok() && r.trim().parse::<u64>().is_ok_and(|r| r > 0)
            );
            ranges.insert(name.clone(), readable);
        }
        let readable = !ranges.is_empty() && ranges.values().all(|r| *r);
        let got = read_os(Path::new("/nonexistent/loom")).cpu_package_energy;
        assert_eq!(got.is_some(), readable, "listed {listed:?}, got {got:?}");
        if let Some(zones) = got {
            assert_eq!(zones.keys().map(String::as_str).collect::<Vec<_>>(), listed);
            for (name, zone) in &zones {
                let range = std::fs::read_to_string(class.join(name).join("max_energy_range_uj"))
                    .expect("listed as readable a moment ago");
                assert_eq!(Some(zone.max_energy_range_uj), range.trim().parse::<u64>().ok());
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(read_os(Path::new("/nonexistent/loom")).cpu_package_energy, None);
    }
}

/// Live, on a host whose package zones this process may read (root, or a
/// daemon user granted them): two ticks just over a second apart accumulate
/// what the real counters gained, through the sampler and onto the record.
/// Where they are not readable it only confirms the record carries nothing.
#[test]
fn live_package_counters_accumulate_onto_the_record_when_readable() {
    let root = Path::new("/nonexistent/loom");
    let first = read_os(root);
    let Some(before) = first.cpu_package_energy.clone() else {
        return;
    };
    let mut sampler = HostStatusSampler::new(HostStatusConfig::default());
    let first_joules = sampler
        .step(&first, 0.0)
        .cpu_package_energy_joules
        .expect("a read zone is a reading");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let second = read_os(root);
    // The zone set changing under the test (hotplug, a driver reload) is not
    // this test's to judge: only two readings of the same packages compare.
    // In a second a real counter either advances or, from the top of its
    // range, wraps.
    let gained: Option<u128> = second.cpu_package_energy.as_ref().and_then(|zones| {
        zones.keys().eq(before.keys()).then(|| {
            zones
                .iter()
                .map(|(name, zone)| {
                    let was = before[name].energy_uj;
                    u128::from(if zone.energy_uj >= was {
                        zone.energy_uj - was
                    } else {
                        zone.max_energy_range_uj - was + zone.energy_uj
                    })
                })
                .sum()
        })
    });
    let second_joules = sampler.step(&second, 1.1).cpu_package_energy_joules;
    let Some(gained) = gained else {
        return;
    };
    assert!(
        approx(second_joules.unwrap(), first_joules + (gained as f64) / 1e6),
        "{first_joules} J then {second_joules:?} J after gaining {gained} µJ"
    );
}

#[test]
fn counter_reset_yields_no_rate_for_that_tick() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    let mut a = readings();
    a.net = Some(NetCounters {
        rx_bytes: 1_000_000,
        tx_bytes: 1_000_000,
    });
    a.cpu = Some(CpuCounters {
        idle: 1_000,
        total: 2_000,
    });
    s.step(&a, 0.0);
    let mut b = readings();
    b.net = Some(NetCounters {
        rx_bytes: 10,
        tx_bytes: 10,
    });
    b.cpu = Some(CpuCounters { idle: 5, total: 10 });
    let r = s.step(&b, 5.0);
    assert!(!r.raw.contains_key("net_rx_bytes_per_sec"));
    assert!(!r.raw.contains_key("net_tx_bytes_per_sec"));
    assert!(!r.raw.contains_key("cpu_utilisation"));
    // The reset sample is the new baseline, so the next tick has a rate.
    let mut c = b.clone();
    c.net = Some(NetCounters {
        rx_bytes: 60,
        tx_bytes: 10,
    });
    let r = s.step(&c, 10.0);
    assert!(approx(r.raw["net_rx_bytes_per_sec"], 10.0));
}

#[test]
fn a_volume_that_is_not_filling_has_no_time_to_full() {
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    s.step(&readings(), 0.0);
    let mut b = readings();
    b.volume_free_bytes = Some(1_000_500); // freeing space
    let r = s.step(&b, 5.0);
    let v = &r.volumes[0];
    assert!(approx(v.raw["vol_fill_rate_bytes_per_sec"], 0.0));
    assert!(!v.raw.contains_key("vol_time_to_full_secs"));
}

#[test]
fn parse_diskstats_sums_whole_disks_only() {
    let text = "\
   8       0 sda 100 0 2000 50 200 0 4000 80 0 700 130 0 0 0 0
   8       1 sda1 90 0 1800 40 190 0 3800 70 0 650 110 0 0 0 0
   7       0 loop0 5 0 40 1 0 0 0 0 0 1 1 0 0 0 0
 259       0 nvme0n1 10 0 100 5 20 0 300 9 0 900 14 0 0 0 0
";
    let whole = |n: &str| matches!(n, "sda" | "nvme0n1" | "loop0");
    let d = parse_diskstats(text, whole).unwrap();
    assert_eq!(d.read_bytes, (2000 + 100) * 512);
    assert_eq!(d.write_bytes, (4000 + 300) * 512);
    assert_eq!(d.io_ms_max, 900);
    assert_eq!(parse_diskstats("", whole), None);
}

#[test]
fn parse_net_dev_skips_loopback() {
    let text = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0
  eth0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0
  eth1: 5 1 0 0 0 0 0 0 7 1 0 0 0 0 0 0
";
    let n = parse_net_dev(text).unwrap();
    assert_eq!((n.rx_bytes, n.tx_bytes), (1005, 2007));
    assert_eq!(parse_net_dev("garbage"), None);
}

#[test]
fn volume_free_bytes_reads_an_existing_ancestor_and_none_for_nothing() {
    let dir = std::env::temp_dir()
        .join("loom-host-status-test-nonexistent")
        .join("a")
        .join("b");
    assert!(volume_free_bytes(&dir).is_some(), "walks up to the existing /tmp");
}

// ---- #12114: admission readers see the filtered record ----

#[test]
fn filtered_readers_smooth_a_one_sample_load_spike() {
    let _slot = TEST_SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    // Six calm ticks at 0.5/core, then one 2.0/core spike one tick later (the old raw gate
    // threshold is 0.9/core).
    let mut last = None;
    for i in 0..6 {
        last = Some(s.step(&readings(), f64::from(i) * 5.0));
    }
    let mut spike = readings();
    spike.load_per_core = Some(2.0);
    let record = s.step(&spike, 30.0);
    publish(&record);
    let raw = latest_raw("cpu_load_per_core").unwrap();
    let filtered = filtered_load_per_core().unwrap();
    clear_latest();
    assert!(last.is_some());
    assert!(raw >= 0.9, "a raw read trips the 0.9 gate threshold: {raw}");
    assert!(filtered < 0.9, "the filtered read does not: {filtered}");
    assert!(filtered > 0.5, "but it does move toward the spike: {filtered}");
}

#[test]
fn filtered_readers_are_absent_until_published_and_never_zero() {
    let _slot = TEST_SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    clear_latest();
    assert_eq!(latest_filtered("cpu_load_per_core"), None);
    assert_eq!(filtered_load_per_core(), None);
    assert_eq!(filtered_loadavg_1m(8), None);
    assert_eq!(filtered_cpu_idle_fraction(), None);
}

#[test]
fn filtered_loadavg_and_idle_are_derived_from_the_filtered_signals() {
    let _slot = TEST_SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    s.step(&readings(), 0.0);
    let mut b = readings();
    b.cpu = Some(CpuCounters {
        idle: 150,
        total: 300,
    });
    publish(&s.step(&b, 5.0));
    let lpc = filtered_load_per_core().unwrap();
    assert!(approx(filtered_loadavg_1m(8).unwrap(), lpc * 8.0));
    // 50% utilisation over the second tick: idle is its complement.
    assert!(approx(filtered_cpu_idle_fraction().unwrap(), 0.5));
    clear_latest();
}

/// Serializes stub write + spawn: a concurrent fork that inherits the stub's
/// still-open write fd makes `exec` fail with ETXTBSY.
#[cfg(target_os = "linux")]
static STUB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(target_os = "linux")]
fn stub_nvidia_smi(name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("loom-nvsmi-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("nvidia-smi");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(target_os = "linux")]
#[test]
fn query_nvidia_smi_times_out_and_returns_none() {
    let _guard = STUB_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stub = stub_nvidia_smi("hang", "exec sleep 30");
    let start = std::time::Instant::now();
    let got = query_nvidia_smi(stub.to_str().unwrap(), std::time::Duration::from_millis(300));
    assert!(matches!(got, Ok(None)), "{got:?}");
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

#[cfg(target_os = "linux")]
#[test]
fn query_nvidia_smi_parses_stub_output() {
    let _guard = STUB_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stub = stub_nvidia_smi("ok", "echo '30, 1000, 16000'");
    let g = query_nvidia_smi(stub.to_str().unwrap(), std::time::Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(g.mem_total_bytes, 16000 * 1024 * 1024);
}

#[cfg(target_os = "linux")]
#[test]
fn query_nvidia_smi_nonzero_exit_and_missing_binary() {
    let _guard = STUB_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stub = stub_nvidia_smi("fail", "echo '30, 1000, 16000'; exit 3");
    let got = query_nvidia_smi(stub.to_str().unwrap(), std::time::Duration::from_secs(5));
    assert!(matches!(got, Ok(None)));
    let err =
        query_nvidia_smi("/nonexistent/nvidia-smi", std::time::Duration::from_secs(1)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn raw_fallback_readers_serve_an_unpublished_host_and_defer_to_the_record() {
    let _slot = TEST_SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    // No record (observability off, no sampler tick): the raw read answers.
    clear_latest();
    assert_eq!(load_per_core_or_raw().is_some(), crate::cpu_headroom::load_per_core().is_some());
    assert_eq!(loadavg_1m_or_raw(8).is_some(), crate::cpu_headroom::read_loadavg_1m().is_some());
    // A published record wins over the raw read.
    let mut s = HostStatusSampler::new(HostStatusConfig::default());
    publish(&s.step(&readings(), 0.0));
    assert_eq!(load_per_core_or_raw(), filtered_load_per_core());
    assert_eq!(loadavg_1m_or_raw(8), filtered_loadavg_1m(8));
    clear_latest();
}

// -- query_nvidia_smi (#15007 slice C) --------------------------------------
// The executor-backed probe: pin the `Err`/`Ok(None)` split `read_gpu`
// depends on (a missing binary is latched, everything else is "no reading"),
// plus full-output capture past a pipe buffer and group termination.

/// An executable `nvidia-smi` stub running `body`.
#[cfg(target_os = "linux")]
fn nvidia_smi_stub(dir: &Path, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("nvidia-smi-stub");
    std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).expect("write stub");
    let mut perms = std::fs::metadata(&bin).expect("stat stub").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bin, perms).expect("chmod stub");
    bin
}

#[test]
#[cfg(target_os = "linux")]
fn query_nvidia_smi_missing_binary_is_a_not_found_spawn_error() {
    let err =
        query_nvidia_smi("/nonexistent/loom-canary-nvidia-smi", std::time::Duration::from_secs(2))
            .expect_err("a missing binary must be Err, not Ok(None)");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
#[cfg(target_os = "linux")]
fn query_nvidia_smi_returns_none_on_a_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let bin = nvidia_smi_stub(dir.path(), "exit 3");
    assert_eq!(
        query_nvidia_smi(bin.to_str().unwrap(), std::time::Duration::from_secs(5)).unwrap(),
        None
    );
}

#[test]
#[cfg(target_os = "linux")]
fn query_nvidia_smi_collects_output_larger_than_the_pipe_buffer() {
    // 16 Ki rows of "50, 1, 2" (~150 KiB, past the 64 KiB pipe buffer). The
    // memory sums prove every row was read: a truncated capture would
    // under-count them.
    let dir = tempfile::tempdir().unwrap();
    let bin = nvidia_smi_stub(
        dir.path(),
        r#"awk 'BEGIN { for (i = 0; i < 16384; i++) print "50, 1, 2" }'"#,
    );
    let readings = query_nvidia_smi(bin.to_str().unwrap(), std::time::Duration::from_secs(30))
        .unwrap()
        .expect("the whole table must parse");
    const MIB: u64 = 1024 * 1024;
    assert!(approx(readings.utilisation, 0.5));
    assert_eq!(readings.mem_used_bytes, 16_384 * MIB);
    assert_eq!(readings.mem_total_bytes, 16_384 * 2 * MIB);
}

#[test]
#[cfg(target_os = "linux")]
fn query_nvidia_smi_timeout_returns_none_and_kills_the_descendants_too() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("grandchild.pid");
    let bin = nvidia_smi_stub(
        dir.path(),
        &format!("/bin/sleep 120 & echo $! > {}; exec /bin/sleep 120", pidfile.display()),
    );
    assert_eq!(
        query_nvidia_smi(bin.to_str().unwrap(), std::time::Duration::from_millis(400)).unwrap(),
        None
    );

    std::thread::sleep(std::time::Duration::from_millis(300));
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("grandchild must have recorded its pid")
        .trim()
        .parse()
        .expect("pid must parse");
    // SAFETY: signal 0 performs error checking only; it never delivers a signal.
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 };
    if alive {
        // SAFETY: cleanup kill of a process this test spawned.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(!alive, "grandchild {pid} outlived the nvidia-smi deadline");
}
