//! Exercise the verdict and exit code on closed and interrupted probe files.

use std::fmt::Write as _;
use std::process::Command;

const HEADER: &str = "# pid=4242\n# start_time_ticks=100\n# daemon_started=1970-01-01T00:00:00Z\n\
                      # interval_secs=5\nepoch\trss_kb\tanon_kb\n";

/// A five-second probe. The callback returns the RSS in MiB, or skips the sample.
fn capture(first_age: u32, last_elapsed: u32, rss: impl Fn(u32) -> Option<u32>) -> String {
    let mut tsv = HEADER.to_owned();
    let mut rows = 0;
    for elapsed in (0..=last_elapsed).step_by(5) {
        if let Some(mib) = rss(elapsed) {
            let kib = 1024 * mib;
            writeln!(tsv, "{}\t{kib}\t{kib}", first_age + elapsed).unwrap();
            rows += 1;
        }
    }
    writeln!(tsv, "# done rows={rows}").unwrap();
    tsv
}

fn run_report(tsv: &str, expected_code: i32) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe.tsv");
    std::fs::write(&path, tsv).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .arg("allocator-report")
        .arg(path)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_code),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
fn only_counting_buckets_contribute_to_the_six_hour_span() {
    // Age 90 min to 7.5 h. Both endpoints land halfway through an hourly bucket.
    let duration = 6 * 3600;
    let last_half_hour = duration - 1800;
    let rss = |t| Some(if t < last_half_hour { 100 } else { 800 });
    let short = run_report(&capture(5400, duration - 5, rss), 3);
    assert!(short.contains("21595 s"), "{short}");

    let out = run_report(&capture(5400, duration, rss), 6);
    assert!(out.contains("net_rss_median_change=+700.0 MiB"), "{out}");

    // Identical endpoints and RSS, but only 121 samples in the final bucket.
    let thin = capture(5400, duration, |t| {
        if t < last_half_hour {
            Some(100)
        } else if t.is_multiple_of(15) {
            Some(800)
        } else {
            None
        }
    });
    let out = run_report(&thin, 3);
    assert!(out.contains("gaps=0"), "{out}");
    assert!(out.contains("19800 s"), "{out}");
}

#[test]
fn thin_interior_hour_prevents_a_verdict_on_an_earlier_run() {
    let tsv = capture(3600, 9 * 3600, |t| {
        if t < 6 * 3600 {
            Some(100)
        } else if t < 7 * 3600 {
            t.is_multiple_of(15).then_some(100)
        } else {
            Some(800)
        }
    });
    let out = run_report(&tsv, 3);
    assert!(out.contains("gaps=0"), "{out}");
    assert!(out.contains("between the first and last counting buckets"), "{out}");
}

#[test]
fn pid_zero_cannot_identify_a_process() {
    let flat = capture(3600, 6 * 3600, |_| Some(100));
    let out = run_report(&flat.replace("# pid=4242", "# pid=0"), 3);
    assert!(out.contains("pid=0"), "{out}");
}

#[test]
fn process_change_before_the_first_sample_is_inconclusive() {
    let out = run_report(&format!("{HEADER}# process_changed rows=0\n"), 3);
    assert!(out.contains("verdict=inconclusive"), "{out}");
    assert!(out.contains("after 0 row"), "{out}");
}
