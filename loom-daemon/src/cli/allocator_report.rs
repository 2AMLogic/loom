//! `loom-daemon allocator-report` (Issue #16591) — summarise a captured
//! `allocator-probe` TSV by daemon age and apply the issue's window rule.
//!
//! [`super::allocator_probe`] writes one row per sample. This reads that file
//! back and reports, in MiB, the per-bucket medians and peaks of RSS, PSS and
//! anonymous memory beside the paired jemalloc counters; the change between
//! the first and the last post-warm-up bucket's RSS medians against a
//! tolerance; and how much of the anonymous growth sits in jemalloc's resident
//! pages. The warm-up is the first `--warmup-secs` of the daemon's life, so
//! the daemon's start time comes from the TSV's `# daemon_started=` line, else
//! `--daemon-started`, else this host's boot time when the capture ran here.
//! A file holding more than one PID is refused: a PID change starts a new
//! window.
//!
//! Exit `0` when the window is complete and within tolerance, `6` when it is
//! complete and over it, `3` when it cannot decide (short, interrupted, or too
//! few post-warm-up buckets).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};

use crate::allocator::procfs;

/// Exit status when the window is complete and its net change is over the
/// tolerance.
pub(crate) const EXIT_TOLERANCE_EXCEEDED: i32 = 6;
/// Exit status when the window cannot decide: short, interrupted, or too few
/// post-warm-up buckets.
pub(crate) const EXIT_INCONCLUSIVE: i32 = 3;

/// The paired jemalloc columns of an `allocator-probe` TSV, in output order.
const JEMALLOC_COLUMNS: [&str; 4] = [
    "jemalloc_allocated_bytes",
    "jemalloc_active_bytes",
    "jemalloc_resident_bytes",
    "jemalloc_retained_bytes",
];
/// Index of jemalloc's `resident` column within [`Sample::jemalloc`].
const JEMALLOC_RESIDENT: usize = 2;
/// Least share of a bucket's expected samples for its median to enter the
/// first-to-last comparison; thinner buckets are listed but not compared.
const MIN_BUCKET_COVERAGE: f64 = 0.5;
/// A gap longer than this many intervals is reported as a hole in the series.
const GAP_INTERVALS: u64 = 3;
const SECS_PER_HOUR: f64 = 3600.0;
const MIB: f64 = 1_048_576.0;

/// A tolerance must be a finite number: `NaN` would make every comparison
/// against it false and certify any capture.
fn finite_tolerance(raw: &str) -> Result<f64, String> {
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(v),
        _ => Err(format!("{raw:?} is not a finite, non-negative number of MiB")),
    }
}

#[derive(clap::Args)]
pub(crate) struct AllocatorReportArgs {
    /// `allocator-probe` TSV file to summarise (`-` reads stdin).
    tsv: PathBuf,

    /// Tolerance in MiB between the last and the first post-warm-up bucket's
    /// RSS median (#16591 proposes 300).
    #[arg(long, default_value_t = 300.0, value_parser = finite_tolerance)]
    tolerance_mib: f64,

    /// Warm-up after the daemon's start, in seconds: those samples are counted
    /// but left out of every median.
    #[arg(long, default_value_t = 3600)]
    warmup_secs: u64,

    /// Reporting bucket length in seconds; 3600 gives hourly medians and peaks.
    #[arg(long, default_value_t = 3600)]
    bucket_secs: u64,

    /// Seconds the samples in consecutive counting buckets must cover for a verdict.
    #[arg(long, default_value_t = 21600)]
    min_duration_secs: u64,

    /// Daemon start time (RFC 3339) when the TSV has no `# daemon_started=`
    /// line and was not captured on this host.
    #[arg(long, value_name = "RFC3339")]
    daemon_started: Option<String>,
}

/// One sampled row in MiB; `None` where the probe wrote `NA`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sample {
    epoch: i64,
    rss: f64,
    pss: Option<f64>,
    anon: f64,
    vmhwm: Option<f64>,
    /// `allocated`, `active`, `resident` and `retained`, in that order.
    jemalloc: [Option<f64>; 4],
}

/// The `# key=value` lines and the closing `# done` / `# process_changed` line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Meta {
    pid: Option<NonZeroU32>,
    start_time_ticks: Option<u64>,
    interval_secs: Option<u64>,
    daemon_started: Option<String>,
    done: Option<u64>,
    process_changed: Option<u64>,
    /// Set when the file names the process more than once and the names
    /// disagree, or a process-identity line does not parse.
    identity_conflict: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Capture {
    meta: Meta,
    samples: Vec<Sample>,
    /// Data rows that did not parse.
    skipped_rows: usize,
}

#[derive(Debug, Clone, Copy)]
struct Options {
    tolerance_mib: f64,
    warmup_secs: u64,
    bucket_secs: u64,
    min_duration_secs: u64,
}

/// Where the daemon's start time came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartSource {
    Tsv,
    Flag,
    HostBootTime,
    Unknown,
}

impl StartSource {
    fn name(self) -> &'static str {
        match self {
            Self::Tsv => "tsv",
            Self::Flag => "--daemon-started",
            Self::HostBootTime => "host boot time",
            Self::Unknown => "unknown",
        }
    }
}

/// First, last, minimum, maximum and median of one series, in MiB.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Series {
    first: f64,
    last: f64,
    min: f64,
    max: f64,
    median: f64,
}

/// Medians and peaks of the post-warm-up samples that fall in one bucket of
/// daemon age.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Bucket {
    index: u64,
    samples: usize,
    first_epoch: i64,
    last_epoch: i64,
    /// Share of the bucket's expected samples that is present, at most 1.
    coverage: f64,
    /// Whether the bucket reaches [`MIN_BUCKET_COVERAGE`].
    counting: bool,
    rss_median: f64,
    rss_peak: f64,
    pss_median: Option<f64>,
    pss_peak: Option<f64>,
    anon_median: f64,
    anon_peak: f64,
    jemalloc_medians: [Option<f64>; 4],
    /// Median of anonymous memory minus jemalloc's resident bytes over the
    /// samples that carry both: stack, mapping and allocator bytes jemalloc
    /// does not count as resident.
    outside_jemalloc_median: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
enum Verdict {
    WithinTolerance,
    ToleranceExceeded,
    /// The window could not decide, and why.
    Inconclusive(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ComparisonWindow {
    span_secs: u64,
    net_rss_mib: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct Report {
    pid: Option<NonZeroU32>,
    daemon_started: Option<DateTime<Utc>>,
    start_source: StartSource,
    first_epoch: Option<i64>,
    last_epoch: Option<i64>,
    /// Elapsed seconds between the first and last sample.
    span_secs: u64,
    interval_secs: Option<u64>,
    gaps: usize,
    longest_gap_secs: u64,
    /// Long gaps and backwards clock steps among post-warm-up samples.
    post_gaps: usize,
    post_longest_gap_secs: u64,
    skipped_rows: usize,
    /// Set when the probe did not close the window with `# done`.
    incomplete_reason: Option<String>,
    warmup_secs: u64,
    warmup_samples: usize,
    post_samples: usize,
    bucket_secs: u64,
    age_first_secs: Option<i64>,
    age_last_secs: Option<i64>,
    /// Per series over the post-warm-up samples, in output order.
    series: Vec<(&'static str, Option<Series>)>,
    /// Samples carrying all four jemalloc columns.
    jemalloc_paired_samples: usize,
    buckets: Vec<Bucket>,
    comparison: Result<ComparisonWindow, &'static str>,
    tolerance_mib: f64,
    /// Least-squares slope of post-warm-up RSS against daemon age.
    slope_mib_per_hour: Option<f64>,
}

impl AllocatorReportArgs {
    pub(crate) fn run(self) -> Result<()> {
        if self.bucket_secs == 0 {
            bail!("--bucket-secs must be at least 1");
        }
        let text = read_tsv(&self.tsv)?;
        let capture = parse_tsv(&text)
            .with_context(|| format!("{} is not an allocator-probe TSV", self.tsv.display()))?;
        if capture.samples.is_empty() && capture.meta.process_changed.is_none() {
            bail!("{} holds no sample rows", self.tsv.display());
        }
        let flag = match self.daemon_started.as_deref() {
            Some(raw) => Some(
                parse_rfc3339(raw)
                    .with_context(|| format!("--daemon-started {raw:?} is not RFC 3339"))?,
            ),
            None => None,
        };
        let host = match (capture.meta.pid, capture.meta.start_time_ticks) {
            (Some(pid), Some(ticks)) => {
                if procfs::start_time_ticks(pid.get()).ok() == Some(ticks) {
                    procfs::boot_time_epoch_secs()
                } else {
                    None
                }
            }
            _ => None,
        };
        let opts = Options {
            tolerance_mib: self.tolerance_mib,
            warmup_secs: self.warmup_secs,
            bucket_secs: self.bucket_secs,
            min_duration_secs: self.min_duration_secs,
        };
        let (report, verdict) = summarise(&capture, flag, host, &opts);
        let mut out = String::new();
        render(&mut out, &report, &verdict);
        print!("{out}");
        std::io::stdout().flush()?;
        let code = match verdict {
            Verdict::WithinTolerance => return Ok(()),
            Verdict::ToleranceExceeded => EXIT_TOLERANCE_EXCEEDED,
            Verdict::Inconclusive(_) => EXIT_INCONCLUSIVE,
        };
        std::process::exit(code);
    }
}

fn read_tsv(path: &PathBuf) -> Result<String> {
    if path.as_os_str() == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("cannot read the probe TSV from stdin")?;
        Ok(text)
    } else {
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
    }
}

fn parse_rfc3339(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

impl Meta {
    /// Record one process-identity value; a later line may repeat it but not
    /// change it, and an unparseable value is never read as absent.
    fn identity<T: std::str::FromStr + PartialEq + std::fmt::Display>(
        slot: &mut Option<T>,
        conflict: &mut Option<String>,
        key: &str,
        value: &str,
    ) {
        match (value.trim().parse::<T>().ok(), slot.as_ref()) {
            (None, _) => {
                conflict.get_or_insert_with(|| format!("`# {key}={value}` is not a valid {key}"));
            }
            (Some(new), Some(old)) if new != *old => {
                conflict.get_or_insert_with(|| {
                    format!("`# {key}=` changes from {old} to {new} within one file")
                });
            }
            (Some(new), _) => *slot = Some(new),
        }
    }

    fn note(&mut self, meta: &str) {
        let Some((key, value)) = meta.split_once('=') else {
            return;
        };
        match key {
            "pid" => Self::identity(&mut self.pid, &mut self.identity_conflict, "pid", value),
            "start_time_ticks" => Self::identity(
                &mut self.start_time_ticks,
                &mut self.identity_conflict,
                "start_time_ticks",
                value,
            ),
            "interval_secs" => self.interval_secs = value.trim().parse().ok(),
            "daemon_started" => {
                self.daemon_started = if value == "NA" {
                    None
                } else {
                    Some(value.to_owned())
                };
            }
            "done rows" => self.done = value.trim().parse().ok(),
            "process_changed rows" => self.process_changed = value.trim().parse().ok(),
            _ => {}
        }
    }
}

fn parse_tsv(text: &str) -> Result<Capture> {
    let mut capture = Capture::default();
    let mut header: Option<Vec<String>> = None;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if let Some(meta) = line.strip_prefix("# ") {
            capture.meta.note(meta);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let Some(columns) = &header else {
            header = Some(line.split('\t').map(str::to_owned).collect());
            continue;
        };
        match parse_row(columns, line) {
            Ok(sample) => capture.samples.push(sample),
            Err(()) => capture.skipped_rows += 1,
        }
    }
    if header.is_none() {
        bail!("no header line");
    }
    Ok(capture)
}

fn number(field: &str) -> Option<f64> {
    let field = field.trim();
    if field == "NA" {
        None
    } else {
        field.parse().ok().filter(|v: &f64| v.is_finite())
    }
}

fn parse_row(columns: &[String], line: &str) -> Result<Sample, ()> {
    let fields: Vec<&str> = line.split('\t').collect();
    let get = |name: &str| {
        columns
            .iter()
            .position(|c| c == name)
            .and_then(|i| fields.get(i).copied())
    };
    let kib = |name: &str| get(name).and_then(number).map(|kb| kb / 1024.0);
    let bytes = |name: &str| get(name).and_then(number).map(|b| b / MIB);
    Ok(Sample {
        epoch: get("epoch").and_then(number).map(|e| e as i64).ok_or(())?,
        rss: kib("rss_kb").ok_or(())?,
        pss: kib("pss_kb"),
        anon: kib("anon_kb").ok_or(())?,
        vmhwm: kib("vmhwm_kb"),
        jemalloc: JEMALLOC_COLUMNS.map(|column| bytes(column)),
    })
}

/// Read the capture, place its samples against the daemon's age and decide.
fn summarise(
    capture: &Capture,
    flag: Option<DateTime<Utc>>,
    boot_epoch_secs: Option<i64>,
    opts: &Options,
) -> (Report, Verdict) {
    let (daemon_started, start_source) = resolve_start(capture, flag, boot_epoch_secs);
    let report = build_report(capture, daemon_started, start_source, opts);
    let verdict = decide(&report, opts);
    (report, verdict)
}

/// The daemon's start time: the TSV first, then `--daemon-started`, then this
/// host's boot time when the sampled process is still the one on this host.
fn resolve_start(
    capture: &Capture,
    flag: Option<DateTime<Utc>>,
    boot_epoch_secs: Option<i64>,
) -> (Option<DateTime<Utc>>, StartSource) {
    if let Some(started) = capture
        .meta
        .daemon_started
        .as_deref()
        .and_then(parse_rfc3339)
    {
        return (Some(started), StartSource::Tsv);
    }
    if let Some(started) = flag {
        return (Some(started), StartSource::Flag);
    }
    if let Some(started) = boot_epoch_secs.and_then(|boot| {
        capture
            .meta
            .start_time_ticks
            .and_then(|ticks| procfs::start_time_wallclock(boot, ticks))
    }) {
        return (Some(started), StartSource::HostBootTime);
    }
    (None, StartSource::Unknown)
}

fn incomplete_reason(capture: &Capture) -> Option<String> {
    if let Some(conflict) = &capture.meta.identity_conflict {
        return Some(format!(
            "the process identity is not consistent ({conflict}); a PID change starts a new window"
        ));
    }
    if capture.meta.pid.is_none() {
        return Some(
            "the file names no valid `# pid=`, so one process cannot be established".to_owned(),
        );
    }
    if let Some(rows) = capture.meta.process_changed {
        return Some(format!(
            "the sampled process ended or its PID was reused after {rows} row(s); a PID change \
             starts a new window"
        ));
    }
    if capture.skipped_rows > 0 {
        return Some(format!("{} data row(s) did not parse", capture.skipped_rows));
    }
    match capture.meta.done {
        None => Some(
            "the probe did not close the window (no `# done` line): it was interrupted or is \
             still running"
                .to_owned(),
        ),
        Some(done) if done as usize != capture.samples.len() => Some(format!(
            "the `# done` footer counts {done} row(s) but the file holds {}",
            capture.samples.len()
        )),
        Some(_) => None,
    }
}

fn gaps(samples: &[Sample], interval_secs: Option<u64>) -> (usize, u64) {
    let Some(interval) = interval_secs else {
        return (0, 0);
    };
    let mut gaps = 0;
    let mut longest = 0;
    for pair in samples.windows(2) {
        // Grouping by daemon age would otherwise hide a backwards clock step.
        if !continuous(pair[0].epoch, pair[1].epoch, interval) {
            gaps += 1;
            longest = longest.max(pair[1].epoch.abs_diff(pair[0].epoch));
        }
    }
    (gaps, longest)
}

fn continuous(first: i64, next: i64, interval: u64) -> bool {
    first <= next && first.abs_diff(next) <= GAP_INTERVALS.saturating_mul(interval)
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

fn median_opt(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| median(values))
}

fn series_of(values: &[f64]) -> Option<Series> {
    let first = *values.first()?;
    let last = *values.last()?;
    Some(Series {
        first,
        last,
        min: values.iter().copied().fold(f64::INFINITY, f64::min),
        max: values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        median: median(values),
    })
}

fn pick(group: &[&Sample], value: impl Fn(&Sample) -> Option<f64>) -> Vec<f64> {
    group.iter().filter_map(|s| value(s)).collect()
}

fn buckets(
    post: &[&Sample],
    origin: i64,
    interval_secs: Option<u64>,
    opts: &Options,
) -> Vec<Bucket> {
    let expected = interval_secs.map(|i| opts.bucket_secs as f64 / i as f64);
    let mut by_index: BTreeMap<u64, Vec<&Sample>> = BTreeMap::new();
    for &sample in post {
        let index = (sample.epoch - origin).max(0) as u64 / opts.bucket_secs;
        by_index.entry(index).or_default().push(sample);
    }
    by_index
        .into_iter()
        .map(|(index, group)| {
            let coverage = expected.map_or(0.0, |n| (group.len() as f64 / n).min(1.0));
            let rss = pick(&group, |s| Some(s.rss));
            Bucket {
                index,
                samples: group.len(),
                first_epoch: group[0].epoch,
                last_epoch: group[group.len() - 1].epoch,
                coverage,
                counting: coverage >= MIN_BUCKET_COVERAGE,
                rss_median: median(&rss),
                rss_peak: rss.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                pss_median: median_opt(&pick(&group, |s| s.pss)),
                pss_peak: pick(&group, |s| s.pss).into_iter().reduce(f64::max),
                anon_median: median(&pick(&group, |s| Some(s.anon))),
                anon_peak: group
                    .iter()
                    .map(|s| s.anon)
                    .fold(f64::NEG_INFINITY, f64::max),
                jemalloc_medians: std::array::from_fn(|i| {
                    median_opt(&pick(&group, |s| s.jemalloc[i]))
                }),
                outside_jemalloc_median: median_opt(&pick(&group, |s| {
                    s.jemalloc[JEMALLOC_RESIDENT].map(|resident| s.anon - resident)
                })),
            }
        })
        .collect()
}

/// Seconds between the first and last observation of the process. Nothing vouches for the
/// process after its last reading, so no sampling interval is credited beyond it.
fn sampled_span(first: i64, last: i64) -> u64 {
    u64::try_from(last.saturating_sub(first)).unwrap_or(0)
}

fn comparison_window(
    buckets: &[Bucket],
    capture: &Capture,
    origin: i64,
    bucket_secs: u64,
) -> Result<ComparisonWindow, &'static str> {
    let mut counting = buckets.iter().filter(|b| b.counting);
    let (Some(first), Some(last)) = (counting.next(), counting.next_back()) else {
        return Err("fewer than two post-warm-up buckets have sufficient coverage");
    };
    // Every bucket index between the two medians must contribute observations.
    let bucket_count = last.index - first.index + 1;
    if counting.count() as u64 + 2 != bucket_count {
        return Err("a bucket between the first and last counting buckets is missing or too thin");
    }
    // A pair of consecutive readings can establish a bucket boundary even when neither
    // falls exactly on it. Otherwise the evidence ends at the reading inside the bucket.
    let observed_edge = |index: u64, inside: i64| {
        let edge = origin.saturating_add_unsigned(index.saturating_mul(bucket_secs));
        let interval = capture.meta.interval_secs.unwrap_or(0);
        if capture.samples.windows(2).any(|pair| {
            let (a, b) = (pair[0].epoch, pair[1].epoch);
            (a..=b).contains(&edge) && continuous(a, b, interval)
        }) {
            edge
        } else {
            inside
        }
    };
    Ok(ComparisonWindow {
        span_secs: sampled_span(
            observed_edge(first.index, first.first_epoch),
            observed_edge(last.index + 1, last.last_epoch),
        ),
        net_rss_mib: last.rss_median - first.rss_median,
    })
}

fn slope_per_hour(points: &[(f64, f64)]) -> Option<f64> {
    let n = points.len();
    if n < 2 {
        return None;
    }
    let mean_x = points.iter().map(|p| p.0).sum::<f64>() / n as f64;
    let mean_y = points.iter().map(|p| p.1).sum::<f64>() / n as f64;
    let sxx = points.iter().map(|p| (p.0 - mean_x).powi(2)).sum::<f64>();
    let sxy = points
        .iter()
        .map(|p| (p.0 - mean_x) * (p.1 - mean_y))
        .sum::<f64>();
    (sxx > 0.0).then(|| sxy / sxx)
}

fn build_report(
    capture: &Capture,
    daemon_started: Option<DateTime<Utc>>,
    start_source: StartSource,
    opts: &Options,
) -> Report {
    let samples = &capture.samples;
    let first_epoch = samples.first().map(|s| s.epoch);
    let last_epoch = samples.last().map(|s| s.epoch);
    let interval_secs = capture.meta.interval_secs.filter(|i| *i > 0);
    let span_secs = match (first_epoch, last_epoch) {
        (Some(a), Some(b)) => sampled_span(a, b),
        _ => 0,
    };
    let (gap_count, longest_gap_secs) = gaps(samples, interval_secs);
    let started_ts = daemon_started.map(|t| t.timestamp());
    let warmup_end = started_ts.map(|t| t + opts.warmup_secs as i64);
    let age = |s: &Sample| started_ts.map(|t| s.epoch - t);
    let age_first_secs = samples.first().and_then(age);
    let age_last_secs = samples.last().and_then(age);
    let post: Vec<&Sample> = samples
        .iter()
        .filter(|s| warmup_end.is_none_or(|end| s.epoch >= end))
        .collect();
    let warmup_samples = samples.len() - post.len();
    let origin = warmup_end.or(first_epoch).unwrap_or(0);
    let series = {
        let all = |f: fn(&Sample) -> Option<f64>| series_of(&pick(&post, f));
        vec![
            ("rss", all(|s| Some(s.rss))),
            ("pss", all(|s| s.pss)),
            ("anonymous", all(|s| Some(s.anon))),
            ("jemalloc allocated", all(|s| s.jemalloc[0])),
            ("jemalloc active", all(|s| s.jemalloc[1])),
            ("jemalloc resident", all(|s| s.jemalloc[JEMALLOC_RESIDENT])),
            ("jemalloc retained", all(|s| s.jemalloc[3])),
            (
                "anonymous minus jemalloc resident",
                all(|s| s.jemalloc[JEMALLOC_RESIDENT].map(|r| s.anon - r)),
            ),
        ]
    };
    let jemalloc_paired_samples = post
        .iter()
        .filter(|s| s.jemalloc.iter().all(Option::is_some))
        .count();
    let post_owned: Vec<Sample> = post.iter().map(|s| **s).collect();
    let (post_gaps, post_longest_gap_secs) = gaps(&post_owned, interval_secs);
    let buckets = buckets(&post, origin, interval_secs, opts);
    let comparison = comparison_window(&buckets, capture, origin, opts.bucket_secs);
    let slope_mib_per_hour = slope_per_hour(
        &post
            .iter()
            .map(|s| ((s.epoch - origin) as f64 / SECS_PER_HOUR, s.rss))
            .collect::<Vec<_>>(),
    );
    Report {
        pid: capture.meta.pid,
        daemon_started,
        start_source,
        first_epoch,
        last_epoch,
        span_secs,
        interval_secs,
        gaps: gap_count,
        longest_gap_secs,
        post_gaps,
        post_longest_gap_secs,
        skipped_rows: capture.skipped_rows,
        incomplete_reason: incomplete_reason(capture),
        warmup_secs: opts.warmup_secs,
        warmup_samples,
        post_samples: post.len(),
        bucket_secs: opts.bucket_secs,
        age_first_secs,
        age_last_secs,
        series,
        jemalloc_paired_samples,
        buckets,
        comparison,
        tolerance_mib: opts.tolerance_mib,
        slope_mib_per_hour,
    }
}

fn decide(report: &Report, opts: &Options) -> Verdict {
    if let Some(reason) = &report.incomplete_reason {
        return Verdict::Inconclusive(reason.clone());
    }
    if report.daemon_started.is_none() {
        return Verdict::Inconclusive(
            "the daemon's start time is unknown: capture with a probe that writes `# \
             daemon_started=`, or pass --daemon-started"
                .to_owned(),
        );
    }
    if report.interval_secs.is_none() {
        return Verdict::Inconclusive(
            "the sampling cadence is unknown (no positive `# interval_secs=`), so coverage and \
             gaps cannot be judged"
                .to_owned(),
        );
    }
    if report.post_gaps > 0 {
        return Verdict::Inconclusive(format!(
            "the post-warm-up samples are not continuous: {} gap(s) or backwards step(s), the longest {} s",
            report.post_gaps, report.post_longest_gap_secs
        ));
    }
    if report.interval_secs.is_some_and(|i| i > opts.bucket_secs) {
        return Verdict::Inconclusive(format!(
            "the sampling cadence of {} s is longer than the {} s bucket, so no bucket can reach \
             {}% coverage",
            report.interval_secs.unwrap_or(0),
            opts.bucket_secs,
            (MIN_BUCKET_COVERAGE * 100.0) as u64
        ));
    }
    let window = match report.comparison {
        Ok(window) => window,
        Err(reason) => return Verdict::Inconclusive(reason.to_owned()),
    };
    if window.span_secs < opts.min_duration_secs {
        return Verdict::Inconclusive(format!(
            "the counting post-warm-up buckets span {} s, shorter than the {} s required",
            window.span_secs, opts.min_duration_secs
        ));
    }
    if !window.net_rss_mib.is_finite() {
        return Verdict::Inconclusive("the RSS change could not be measured".to_owned());
    }
    if !opts.tolerance_mib.is_finite() {
        return Verdict::Inconclusive("the tolerance is not a finite number".to_owned());
    }
    if window.net_rss_mib > opts.tolerance_mib {
        Verdict::ToleranceExceeded
    } else {
        Verdict::WithinTolerance
    }
}

fn iso(epoch: i64) -> String {
    DateTime::<Utc>::from_timestamp(epoch, 0)
        .map_or_else(|| "NA".to_owned(), |t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn opt(values: Option<i64>) -> String {
    values.map_or_else(|| "NA".to_owned(), |v| v.to_string())
}

fn mib(value: Option<f64>) -> String {
    value.map_or_else(|| "NA".to_owned(), |v| format!("{v:.1}"))
}

fn render(out: &mut String, report: &Report, verdict: &Verdict) {
    let started = report
        .daemon_started
        .map_or_else(|| "unknown".to_owned(), |t| t.to_rfc3339());
    let _ = writeln!(
        out,
        "allocator-report (issue #16591): pid={} daemon_started={started} (start source: {})",
        report
            .pid
            .map_or_else(|| "unknown".to_owned(), |p| p.to_string()),
        report.start_source.name()
    );
    let _ = writeln!(
        out,
        "samples={} skipped={} span_secs={} interval_secs={} gaps={} longest_gap_secs={}",
        report.warmup_samples + report.post_samples,
        report.skipped_rows,
        report.span_secs,
        report
            .interval_secs
            .map_or_else(|| "NA".to_owned(), |i| i.to_string()),
        report.gaps,
        report.longest_gap_secs
    );
    if let (Some(first), Some(last)) = (report.first_epoch, report.last_epoch) {
        let _ = writeln!(
            out,
            "first_sample={} daemon_age_secs={} last_sample={} daemon_age_secs={}",
            iso(first),
            opt(report.age_first_secs),
            iso(last),
            opt(report.age_last_secs)
        );
    }
    let _ = writeln!(
        out,
        "warmup_secs={} warmup_samples={} post_warmup_samples={}",
        report.warmup_secs, report.warmup_samples, report.post_samples
    );
    let _ =
        writeln!(out, "series over post-warm-up samples (MiB): first / last / min / max / median");
    for (name, series) in &report.series {
        match series {
            Some(s) => {
                let _ = writeln!(
                    out,
                    "  {name:<36} {:.1} / {:.1} / {:.1} / {:.1} / {:.1}",
                    s.first, s.last, s.min, s.max, s.median
                );
            }
            None => {
                let _ = writeln!(out, "  {name:<36} NA");
            }
        }
    }
    let _ = writeln!(
        out,
        "jemalloc_paired_samples={} (of {} post-warm-up)",
        report.jemalloc_paired_samples, report.post_samples
    );
    if report.buckets.is_empty() {
        let _ = writeln!(out, "buckets: none fall after the warm-up");
    } else {
        let age_from_secs = report.warmup_secs as i64;
        let _ = writeln!(
            out,
            "buckets by daemon age (bucket_secs={}; counting needs >={}% coverage):",
            report.bucket_secs,
            (MIN_BUCKET_COVERAGE * 100.0) as u64
        );
        let _ = writeln!(
            out,
            "  {:>3} {:>9} {:>9} {:>7} {:>8}  {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}  {:>9} {:>9} {:>9} {:>9}  {:>9}  counting",
            "#",
            "age_from",
            "age_to",
            "samples",
            "coverage",
            "rss_med",
            "rss_peak",
            "pss_med",
            "pss_peak",
            "anon_med",
            "anon_peak",
            "alloc",
            "active",
            "resident",
            "retained",
            "anon-resid"
        );
        for b in &report.buckets {
            let _ = writeln!(
                out,
                "  {:>3} {:>9} {:>9} {:>7} {:>7.0}%  {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}  {:>9} {:>9} {:>9} {:>9}  {:>9}  {}",
                b.index,
                age_from_secs + b.index as i64 * report.bucket_secs as i64,
                age_from_secs + (b.index + 1) as i64 * report.bucket_secs as i64,
                b.samples,
                b.coverage * 100.0,
                mib(Some(b.rss_median)),
                mib(Some(b.rss_peak)),
                mib(b.pss_median),
                mib(b.pss_peak),
                mib(Some(b.anon_median)),
                mib(Some(b.anon_peak)),
                mib(b.jemalloc_medians[0]),
                mib(b.jemalloc_medians[1]),
                mib(b.jemalloc_medians[JEMALLOC_RESIDENT]),
                mib(b.jemalloc_medians[3]),
                mib(b.outside_jemalloc_median),
                if b.counting { "yes" } else { "no" }
            );
        }
    }
    let _ = writeln!(
        out,
        "net_rss_median_change={} MiB (last counting bucket minus first) tolerance={:.0} MiB",
        signed(report.comparison.ok().map(|w| w.net_rss_mib)),
        report.tolerance_mib
    );
    let _ = writeln!(
        out,
        "rss_slope={} MiB/hour (least squares over post-warm-up samples)",
        signed(report.slope_mib_per_hour)
    );
    match verdict {
        Verdict::WithinTolerance => {
            let _ = writeln!(out, "verdict=within_tolerance");
        }
        Verdict::ToleranceExceeded => {
            let _ = writeln!(out, "verdict=tolerance_exceeded");
        }
        Verdict::Inconclusive(reason) => {
            let _ = writeln!(out, "verdict=inconclusive: {reason}");
        }
    }
}

fn signed(value: Option<f64>) -> String {
    value.map_or_else(|| "NA".to_owned(), |v| format!("{v:+.1}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::allocator_probe::HEADER;

    const PID: u32 = 4242;
    /// 2023-11-14T22:13:20Z.
    const T0: i64 = 1_700_000_000;

    /// A synthetic probe file: `n` rows every `interval` s from `first_epoch`
    /// carrying `[rss, anonymous, jemalloc allocated, jemalloc resident]` MiB.
    fn probe(
        first_epoch: i64,
        daemon_started: Option<i64>,
        interval: i64,
        n: usize,
        footer: &str,
        row: impl Fn(usize) -> [f64; 4],
    ) -> String {
        let mut text = format!("# pid={PID}\n# start_time_ticks=100\n");
        match daemon_started {
            Some(t) => {
                text += &format!(
                    "# daemon_started={}\n",
                    DateTime::<Utc>::from_timestamp(t, 0).unwrap().to_rfc3339()
                );
            }
            None => text += "# daemon_started=NA\n",
        }
        text += &format!(
            "# interval_secs={interval}\n# duration_secs=0\n# started=x\n# \
             glibc_thread_heap_reservation_bytes=67108864\n{HEADER}\n"
        );
        for i in 0..n {
            let [rss, anon, allocated, resident] = row(i);
            let epoch = first_epoch + i as i64 * interval;
            text += &format!(
                "{epoch}\t00:00:00\t{:.0}\tNA\t{:.0}\tNA\t48\t0\t0\t0\t0\t0\t0\t0\t0\t{:.0}\tNA\t{:.0}\tNA\n",
                rss * 1024.0,
                anon * 1024.0,
                allocated * MIB,
                resident * MIB
            );
        }
        text += footer;
        text
    }

    fn opts() -> Options {
        Options {
            tolerance_mib: 300.0,
            warmup_secs: 3600,
            bucket_secs: 3600,
            min_duration_secs: 21600,
        }
    }

    /// Seven hours from daemon age 10 min, closed with `# done`.
    fn seven_hours(row: impl Fn(usize) -> [f64; 4]) -> Capture {
        let text = probe(T0 + 600, Some(T0), 5, 5041, "# done rows=5041\n", row);
        parse_tsv(&text).unwrap()
    }

    fn flat(i: usize) -> [f64; 4] {
        [700.0 + (i % 7) as f64, 650.0, 300.0, 500.0]
    }

    #[test]
    fn seven_hour_flat_window_is_within_tolerance() {
        let capture = seven_hours(flat);
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert_eq!(report.start_source, StartSource::Tsv);
        assert_eq!(report.warmup_samples + report.post_samples, 5041);
        assert_eq!(report.warmup_samples, 600);
        assert_eq!(report.post_samples, 4441);
        assert_eq!(report.incomplete_reason, None);
        assert_eq!(report.buckets.len(), 7);
        assert!(report.buckets[..6].iter().all(|b| b.counting));
        assert!(!report.buckets[6].counting, "a partial last bucket is listed, not compared");
        assert_eq!(report.jemalloc_paired_samples, 0, "active and retained are NA");
        let window = report.comparison.unwrap();
        assert_eq!(window.span_secs, 6 * 3600);
        assert!(window.net_rss_mib.abs() < 2.0, "{window:?}");
        assert!(report.slope_mib_per_hour.unwrap().abs() < 1.0);
        assert_eq!(verdict, Verdict::WithinTolerance);
    }

    /// 4440 post-warm-up samples at 100 MiB/hour is 616.67 MiB of RSS growth.
    const GROWN: f64 = 4440.0 * 500.0 / 3600.0;

    #[test]
    fn growth_over_the_tolerance_is_reported_against_it() {
        let capture = seven_hours(|i| {
            let grown = i as f64 * 500.0 / 3600.0;
            [700.0 + grown, 650.0 + grown, 300.0, 500.0 + grown]
        });
        let (report, verdict) = summarise(&capture, None, None, &opts());
        let net = report.comparison.unwrap().net_rss_mib;
        assert!((480.0..520.0).contains(&net), "net {net}");
        assert!((99.0..101.0).contains(&report.slope_mib_per_hour.unwrap()));
        assert_eq!(verdict, Verdict::ToleranceExceeded);
        let delta = |series: usize| {
            let s = report.series[series].1.unwrap();
            s.last - s.first
        };
        assert!((delta(2) - GROWN).abs() < 1e-3, "anonymous grows with RSS");
        assert!(delta(3).abs() < 1e-3, "live allocations stay flat");
        assert!(
            (delta(5) - GROWN).abs() < 1e-3,
            "anonymous grew with jemalloc's resident pages, not with live allocations"
        );
        assert_eq!(
            report.buckets[5].outside_jemalloc_median,
            Some(150.0),
            "anonymous minus jemalloc resident stays flat"
        );
    }

    #[test]
    fn incomplete_windows_cannot_decide() {
        let done = "# done rows=721\n";
        let short = parse_tsv(&probe(T0, Some(T0), 5, 721, done, flat)).unwrap();
        let (report, verdict) = summarise(&short, None, None, &opts());
        assert_eq!(report.incomplete_reason, None);
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("fewer than two")));

        let reused =
            parse_tsv(&probe(T0 + 600, Some(T0), 5, 5041, "# process_changed rows=5041\n", flat))
                .unwrap();
        let (report, verdict) = summarise(&reused, None, None, &opts());
        assert!(report
            .incomplete_reason
            .as_deref()
            .unwrap()
            .contains("PID was reused"));
        assert!(matches!(verdict, Verdict::Inconclusive(_)));

        let open = parse_tsv(&probe(T0 + 600, Some(T0), 5, 5041, "", flat)).unwrap();
        let (report, _) = summarise(&open, None, None, &opts());
        assert!(report
            .incomplete_reason
            .as_deref()
            .unwrap()
            .contains("did not close"));

        let miscounted =
            parse_tsv(&probe(T0 + 600, Some(T0), 5, 5041, "# done rows=5040\n", flat)).unwrap();
        let (report, _) = summarise(&miscounted, None, None, &opts());
        assert!(report
            .incomplete_reason
            .as_deref()
            .unwrap()
            .contains("holds 5041"));

        let all_warmup =
            parse_tsv(&probe(T0, Some(T0), 5, 361, done.replace("721", "361").as_str(), flat))
                .unwrap();
        let (report, verdict) = summarise(&all_warmup, None, None, &opts());
        assert_eq!(report.warmup_samples, 361, "every sample is younger than the warm-up");
        assert!(report.buckets.is_empty());
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("fewer than two")));
    }

    #[test]
    fn six_hours_including_warmup_is_not_six_post_warmup_hours() {
        // The final observation is at age 21,595 s. Warm-up ends at age 3,600 s.
        let text = probe(T0, Some(T0), 5, 4320, "# done rows=4320\n", flat);
        let capture = parse_tsv(&text).unwrap();
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert_eq!(report.comparison.unwrap().span_secs, 21_595 - 3_600);
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("post-warm-up")));
    }

    #[test]
    fn a_non_dividing_cadence_does_not_round_up_a_thin_bucket() {
        let opts = Options {
            warmup_secs: 0,
            bucket_secs: 15,
            min_duration_secs: 30,
            ..opts()
        };
        let mut capture = parse_tsv(&probe(T0, Some(T0), 6, 8, "# done rows=7\n", flat)).unwrap();
        capture.samples.retain(|s| s.epoch != T0 + 24);
        let (report, verdict) = summarise(&capture, None, None, &opts);
        // One sample at a six-second cadence covers 40% of the middle bucket.
        assert!(!report.buckets[1].counting);
        assert_eq!(report.post_gaps, 0);
        assert!(matches!(verdict, Verdict::Inconclusive(_)));
    }

    #[test]
    fn the_final_interval_is_not_credited_beyond_the_last_observation() {
        let opts = Options {
            warmup_secs: 0,
            bucket_secs: 60,
            min_duration_secs: 150,
            ..opts()
        };
        let mut capture = parse_tsv(&probe(T0, Some(T0), 60, 2, "# done rows=2\n", flat)).unwrap();
        capture.samples[1].epoch = T0 + 110;
        let (report, verdict) = summarise(&capture, None, None, &opts);
        assert_eq!(report.comparison.unwrap().span_secs, 110);
        assert!(matches!(verdict, Verdict::Inconclusive(_)));
    }

    #[test]
    fn a_short_lived_pid_is_not_credited_a_final_interval() {
        // Rows at ages 0, 3 and 6 s: the process was never seen at 9 s.
        let opts = Options {
            warmup_secs: 0,
            bucket_secs: 3,
            min_duration_secs: 9,
            ..opts()
        };
        let capture = parse_tsv(&probe(T0, Some(T0), 3, 3, "# done rows=3\n", flat)).unwrap();
        let (report, verdict) = summarise(&capture, None, None, &opts);
        assert_eq!(report.comparison.unwrap().span_secs, 6);
        assert!(matches!(verdict, Verdict::Inconclusive(_)), "{verdict:?}");
    }

    #[test]
    fn observations_bracket_the_start_and_end_of_six_counting_hours() {
        let mut capture =
            parse_tsv(&probe(T0 + 600, Some(T0), 5, 5040, "# done rows=5040\n", flat)).unwrap();
        let shift = |capture: &mut Capture, age| {
            let reading = capture
                .samples
                .iter_mut()
                .find(|s| s.epoch == T0 + age)
                .unwrap();
            reading.epoch += 1;
        };
        shift(&mut capture, 3600);
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert_eq!(report.comparison.unwrap().span_secs, 21_600);
        assert_eq!(verdict, Verdict::WithinTolerance);

        // A late reading in the thin trailing bucket cannot add a second to the window.
        shift(&mut capture, 25_200);
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert_eq!(report.comparison.unwrap().span_secs, 21_600);
        assert_eq!(verdict, Verdict::WithinTolerance);

        // Without a nearby warm-up reading, observation begins at 3,601.
        capture
            .samples
            .retain(|s| !(3500..=3600).contains(&(s.epoch - T0)));
        capture.meta.done = Some(capture.samples.len() as u64);
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert_eq!(report.comparison.unwrap().span_secs, 21_599);
        assert!(matches!(verdict, Verdict::Inconclusive(_)));
    }

    #[test]
    fn grouping_by_daemon_age_cannot_turn_a_reversed_capture_into_a_window() {
        let mut capture =
            parse_tsv(&probe(T0 + 3600, Some(T0), 60, 540, "# done rows=540\n", flat)).unwrap();
        capture.samples.reverse();
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert!(report.comparison.unwrap().span_secs >= 6 * 3600);
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("not continuous")));
    }

    #[test]
    fn a_gap_in_the_post_warmup_samples_cannot_decide() {
        let mut capture = seven_hours(flat);
        // Keep only daemon ages 0-2 h and 6-7 h.
        capture.samples.retain(|s| {
            let age = s.epoch - T0;
            !(2 * 3600..6 * 3600).contains(&age)
        });
        capture.meta.done = Some(capture.samples.len() as u64);
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert!(report.post_gaps > 0);
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("not continuous")));
    }

    #[test]
    fn an_unknown_cadence_cannot_decide() {
        let mut capture = seven_hours(flat);
        capture.meta.interval_secs = None;
        let (_, verdict) = summarise(&capture, None, None, &opts());
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("cadence")));
        capture.meta.interval_secs = Some(0);
        let (_, verdict) = summarise(&capture, None, None, &opts());
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("cadence")));
        // Two rows six hours apart with no cadence.
        capture.meta.interval_secs = None;
        capture.samples = vec![capture.samples[0], capture.samples[0]];
        capture.samples[1].epoch += 6 * 3600 + 3600;
        capture.meta.done = Some(2);
        let (_, verdict) = summarise(&capture, None, None, &opts());
        assert!(matches!(verdict, Verdict::Inconclusive(_)));
    }

    #[test]
    fn non_finite_values_are_never_accepted() {
        assert!(finite_tolerance("NaN").is_err());
        assert!(finite_tolerance("inf").is_err());
        assert!(finite_tolerance("-1").is_err());
        assert_eq!(finite_tolerance("300"), Ok(300.0));
        assert_eq!(number("NaN"), None);
        assert_eq!(number("inf"), None);

        let text = probe(T0 + 600, Some(T0), 5, 5041, "# done rows=5041\n", flat);
        let mut capture = parse_tsv(&text).unwrap();
        capture.samples.last_mut().unwrap().rss = f64::NAN;
        let tail = (capture.samples.len() - 720)..capture.samples.len();
        for s in &mut capture.samples[tail] {
            s.rss = f64::NAN;
        }
        let (_, verdict) = summarise(&capture, None, None, &opts());
        assert!(matches!(verdict, Verdict::Inconclusive(_)), "{verdict:?}");
    }

    #[test]
    fn a_window_inside_the_warmup_only_with_a_zero_warmup_is_decidable() {
        let text = probe(T0, Some(T0), 5, 361, "# done rows=361\n", flat);
        let capture = parse_tsv(&text).unwrap();
        let opts = Options {
            warmup_secs: 0,
            bucket_secs: 300,
            min_duration_secs: 1800,
            ..opts()
        };
        let (report, verdict) = summarise(&capture, None, None, &opts);
        assert_eq!(report.warmup_samples, 0);
        assert_eq!(report.buckets.len(), 7, "361 samples at 5 s span seven 300 s buckets");
        assert!(report.buckets[..6].iter().all(|b| b.counting));
        assert!(!report.buckets[6].counting);
        assert_eq!(verdict, Verdict::WithinTolerance);
    }

    #[test]
    fn daemon_start_comes_from_the_tsv_then_the_flag_then_the_host() {
        let flag = DateTime::<Utc>::from_timestamp(T0 - 999, 0);
        let from_tsv = parse_tsv(&probe(T0, Some(T0), 5, 3, "", flat)).unwrap();
        assert_eq!(
            resolve_start(&from_tsv, flag, Some(T0 - 5)),
            (
                Some(
                    from_tsv
                        .meta
                        .daemon_started
                        .as_deref()
                        .and_then(parse_rfc3339)
                        .unwrap()
                ),
                StartSource::Tsv
            )
        );

        let na = parse_tsv(&probe(T0, None, 5, 3, "# done rows=3\n", flat)).unwrap();
        assert_eq!(resolve_start(&na, flag, Some(T0 - 5)), (flag, StartSource::Flag));
        // 100 ticks at CLK_TCK 100 is one second after boot.
        assert_eq!(
            resolve_start(&na, None, Some(T0 - 5)),
            (DateTime::<Utc>::from_timestamp(T0 - 4, 0), StartSource::HostBootTime)
        );
        assert_eq!(resolve_start(&na, None, None), (None, StartSource::Unknown));

        let (_, verdict) = summarise(&na, None, None, &opts());
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("--daemon-started")));
    }

    #[test]
    fn rows_pair_columns_by_header_and_count_what_does_not_parse() {
        let mut text = probe(T0, None, 5, 2, "", flat);
        let shuffled = "epoch\trss_kb\tjemalloc_resident_bytes\tpss_kb\tanon_kb\n";
        text = text.replace(HEADER, shuffled);
        text += "garbage\n1796338815\t1000\t2000\t3000\t4000\n";
        let capture = parse_tsv(&text).unwrap();
        assert_eq!(capture.skipped_rows, 3, "rows that do not fit the header are counted");
        let [last] = capture.samples[..] else {
            panic!("one row fits the shuffled header");
        };
        assert_eq!(last.rss, 1000.0 / 1024.0);
        assert_eq!(last.pss, Some(3000.0 / 1024.0));
        assert_eq!(last.anon, 4000.0 / 1024.0);
        assert_eq!(last.jemalloc[JEMALLOC_RESIDENT], Some(2000.0 / MIB));
        assert_eq!(last.jemalloc[0], None);
        assert_eq!(last.epoch, 1_796_338_815);
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert_eq!(report.skipped_rows, 3);
        assert!(matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("did not parse")));
        assert!(parse_tsv("# pid=1\n").is_err(), "a file without a header is refused");
    }

    #[test]
    fn gaps_are_counted_and_the_report_renders_every_section() {
        let text = probe(T0 + 600, Some(T0), 5, 5000, "", flat);
        // Drop 540 rows (daemon ages 7200 to 9900 s): three quarters of the
        // second post-warm-up bucket.
        let kept: Vec<&str> = text
            .lines()
            .filter(|l| {
                l.starts_with('#')
                    || l.split('\t')
                        .next()
                        .and_then(|e| e.parse::<i64>().ok())
                        .is_none_or(|e| !(T0 + 7200..T0 + 9900).contains(&e))
            })
            .collect();
        let mut text = kept.join("\n");
        text += "\n# done rows=4460\n";
        let capture = parse_tsv(&text).unwrap();
        assert_eq!(capture.samples.len(), 4460);
        let (report, _) = summarise(&capture, None, None, &opts());
        assert_eq!(report.incomplete_reason, None);
        assert_eq!(
            (report.gaps, report.longest_gap_secs),
            (1, 2705),
            "540 dropped rows leave a 541-interval hole"
        );
        let thin = &report.buckets[1];
        assert_eq!(
            (thin.index, thin.samples, thin.counting),
            (1, 180, false),
            "the thin bucket is listed but not compared"
        );
        assert!(report.buckets.iter().filter(|b| b.counting).count() == 5);

        let mut out = String::new();
        render(&mut out, &report, &Verdict::Inconclusive("x".to_owned()));
        for needle in [
            "allocator-report (issue #16591)",
            "series over post-warm-up",
            "jemalloc_paired_samples=",
            "buckets by daemon age",
            "net_rss_median_change=",
            "rss_slope=",
            "verdict=inconclusive: x",
        ] {
            assert!(out.contains(needle), "missing {needle:?} in:\n{out}");
        }
    }

    #[test]
    fn an_undersampled_tail_or_a_long_cadence_cannot_decide() {
        // 100 MiB for two hours then 800 MiB, one sample in nine kept after
        // daemon age 3 h: the last hours fall under 50% coverage.
        let mut capture =
            seven_hours(|i| [if i < 1440 { 100.0 } else { 800.0 }, 650.0, 300.0, 500.0]);
        capture.samples.retain(|s| {
            let age = s.epoch - T0;
            age < 3 * 3600 || (age % 45) == 0
        });
        capture.meta.done = Some(capture.samples.len() as u64);
        let (report, verdict) = summarise(&capture, None, None, &opts());
        assert!(report.comparison.unwrap().span_secs < 6 * 3600);
        assert!(matches!(verdict, Verdict::Inconclusive(_)), "{verdict:?}");

        let mut sparse = seven_hours(flat);
        sparse.meta.interval_secs = Some(10_800);
        sparse
            .samples
            .retain(|s| matches!(s.epoch - T0, 3600 | 14400));
        sparse.meta.done = Some(sparse.samples.len() as u64);
        let (_, verdict) = summarise(&sparse, None, None, &opts());
        assert!(
            matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("longer than")),
            "{verdict:?}"
        );
    }

    #[test]
    fn a_missing_or_changing_process_identity_cannot_decide() {
        let good = probe(T0 + 600, Some(T0), 5, 5041, "# done rows=5041\n", flat);
        let no_pid = parse_tsv(&good.replace("# pid=4242\n", "")).unwrap();
        let (_, verdict) = summarise(&no_pid, None, None, &opts());
        assert!(
            matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("`# pid=`")),
            "{verdict:?}"
        );

        let swapped = good.replacen("\n# done", "\n# pid=4243\n# done", 1);
        let (_, verdict) = summarise(&parse_tsv(&swapped).unwrap(), None, None, &opts());
        assert!(
            matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("not consistent")),
            "{verdict:?}"
        );

        let reused = good.replacen("\n# done", "\n# start_time_ticks=999\n# done", 1);
        let (_, verdict) = summarise(&parse_tsv(&reused).unwrap(), None, None, &opts());
        assert!(
            matches!(verdict, Verdict::Inconclusive(ref r) if r.contains("start_time_ticks")),
            "{verdict:?}"
        );

        let repeated = good.replacen("\n# done", "\n# pid=4242\n# done", 1);
        let (report, _) = summarise(&parse_tsv(&repeated).unwrap(), None, None, &opts());
        assert_eq!(report.incomplete_reason, None, "repeating the same identity is fine");
    }
}
