//! OpenCode `bootstrapping`→`init`, read from `opencode.log` (Issue #16377).
//!
//! Every OpenCode start logs `bootstrapping` and, once its plugin loader and
//! config are done, `init` — the wait between them is where a registry
//! round-trip for the guard plugin used to sit, and where a stalled registry
//! held a start for minutes. Nothing in Loom observes the harness's own log
//! after a launch `exec`s into it, so before this module the distribution
//! existed only on each host's disk. This is the reader that makes it a
//! series: on its own ticker ([`spawn_task`]) it reads the new bytes of every
//! `opencode.log` the daemon can see, pairs the two lines by their `run` id,
//! and exports per interval:
//!
//! - `loom.native.opencode_bootstrap_bucket{le}` (delta counter): bootstraps
//!   that reached `init` within `le` seconds, `le` one of [`BUCKETS`] or
//!   `+inf`. Cumulative, so `+inf` is the total and each lower bucket the
//!   share that was that fast — the shape of the distribution in five points.
//! - `loom.native.opencode_bootstrap_seconds` (delta counter): their summed
//!   duration; over the `+inf` count, the mean.
//! - `loom.native.opencode_bootstrap_seconds_max` (gauge): the slowest of the
//!   interval — the one a registry stall shows up in first.
//!
//! A bootstrap slower than [`SLOW_BOOTSTRAP`] is also logged at WARN, so a
//! host with no exporter still records the stall in `daemon.log`.
//!
//! # Which logs
//!
//! The same stores [`crate::opencode_usage::discover_opencode_dbs`] reads
//! usage from, each with `log/opencode.log` beside its `opencode.db`: the
//! operator's own XDG default, every Loom-managed
//! `~/.loom/opt/opencode-<ver>/`, and the most recently written per-launch
//! directories under the native-tools base (where every guarded launch's
//! `XDG_DATA_HOME` points unless a wrapper pins its own).
//!
//! # Read once, however often the daemon restarts
//!
//! Per file the sampler keeps a byte offset and the runs whose `init` it has
//! not seen yet, and reads only what was appended since. A file first seen
//! larger than [`FRESH_FILE_BYTES`] is history: reading starts at its end.
//! A small file is read from its start only if it was written since the
//! daemon started — a per-launch log an earlier daemon already counted is
//! left alone, and a file that shrinks (rotation) is read again from `0`.
//! A `bootstrapping` whose `init` never comes is kept, bounded by
//! [`MAX_OPEN_RUNS`], and never counted: an unreached start is not a
//! duration, and the launch's own outcome already says it failed.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::telemetry::ops::{MetricName, MetricPoint, MetricValue};

/// Bucket upper bounds in seconds; `+inf` ([`INF_LABEL`]) is the last.
pub const BUCKETS: [f64; 4] = [1.0, 5.0, 20.0, 60.0];

/// The label value of the unbounded bucket.
pub const INF_LABEL: &str = "+inf";

/// A `bootstrapping`→`init` longer than this is logged at WARN.
pub const SLOW_BOOTSTRAP: f64 = 20.0;

/// How often the logs are read.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(60);

/// A file first seen larger than this is history: reading starts at its end.
pub const FRESH_FILE_BYTES: u64 = 1024 * 1024;

/// Most bytes one poll reads from one file; the rest is the next poll's.
pub const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

/// Most files (and most open runs per file) kept between polls.
pub const MAX_OPEN_RUNS: usize = 4096;

/// A completed bootstrap: `init` minus `bootstrapping`, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bootstrap {
    pub seconds: f64,
}

/// Everything the sampler remembers between polls.
#[derive(Debug)]
pub struct Sampler {
    /// When this daemon started reading: a file not written since is history.
    started: SystemTime,
    files: BTreeMap<PathBuf, FileCursor>,
}

#[derive(Debug, Default)]
struct FileCursor {
    /// Bytes already consumed, always on a line boundary.
    offset: u64,
    /// `run` id → `bootstrapping` timestamp, for runs still awaiting `init`.
    open: BTreeMap<String, f64>,
    /// Whether the first-sight rule has placed `offset` yet.
    started: bool,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    /// A sampler whose history cut-off is now.
    #[must_use]
    pub fn new() -> Self {
        Self::starting_at(SystemTime::now())
    }

    /// A sampler that treats nothing written before `started` as new.
    #[must_use]
    pub fn starting_at(started: SystemTime) -> Self {
        Sampler {
            started,
            files: BTreeMap::new(),
        }
    }

    /// Read what was appended to `logs` since the last poll.
    ///
    /// A path that no longer exists (a reaped launch) is forgotten; a path
    /// that cannot be read is left as it is and tried again next poll.
    pub fn poll(&mut self, logs: impl IntoIterator<Item = PathBuf>) -> Vec<Bootstrap> {
        let mut done = Vec::new();
        for path in logs {
            if std::fs::symlink_metadata(&path).is_err() {
                // A reaped launch, or a path nothing can read: forgotten, so
                // a file that reappears is a new file.
                self.files.remove(&path);
                continue;
            }
            match read_new(&path, self.started, self.files.entry(path.clone()).or_default()) {
                Ok(bootstraps) => done.extend(bootstraps),
                Err(Error::Gone) => {
                    self.files.remove(&path);
                }
                Err(Error::Unreadable) => {}
            }
        }
        if self.files.len() > MAX_OPEN_RUNS {
            let excess = self.files.len() - MAX_OPEN_RUNS;
            let drop: Vec<PathBuf> = self.files.keys().take(excess).cloned().collect();
            for path in drop {
                self.files.remove(&path);
            }
        }
        done
    }
}

enum Error {
    Gone,
    Unreadable,
}

/// Read one file's new complete lines through `cursor`.
fn read_new(
    path: &Path,
    started: SystemTime,
    cursor: &mut FileCursor,
) -> Result<Vec<Bootstrap>, Error> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Error::Gone),
        Err(_) => return Err(Error::Unreadable),
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => return Err(Error::Unreadable),
    };
    let len = metadata.len();
    if cursor.offset == 0 && cursor.open.is_empty() && !cursor.started {
        // First sight.
        if len > FRESH_FILE_BYTES {
            cursor.offset = len;
        } else if metadata.modified().is_ok_and(|mtime| mtime < started) {
            // Written before this daemon: whatever it holds was counted, or
            // never will be. Start at the end so a later append is still new.
            cursor.offset = len;
        }
        cursor.started = true;
    }
    if len < cursor.offset {
        // Truncated or rotated: a new file under the old name.
        cursor.offset = 0;
        cursor.open.clear();
    }
    if len == cursor.offset {
        return Ok(Vec::new());
    }
    let want = (len - cursor.offset).min(MAX_READ_BYTES);
    let mut chunk = Vec::with_capacity(usize::try_from(want).unwrap_or(usize::MAX));
    if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
        return Err(Error::Unreadable);
    }
    if file.take(want).read_to_end(&mut chunk).is_err() {
        return Err(Error::Unreadable);
    }
    // Only whole lines: the rest of a line being written is next poll's.
    let consumed = chunk
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |at| at + 1);
    chunk.truncate(consumed);
    cursor.offset += consumed as u64;
    Ok(feed(cursor, &chunk))
}

/// Pair the `bootstrapping` and `init` lines of `chunk` by run id.
fn feed(cursor: &mut FileCursor, chunk: &[u8]) -> Vec<Bootstrap> {
    let mut done = Vec::new();
    for line in chunk.split(|&b| b == b'\n') {
        let Some((run, message)) = fields(line) else {
            continue;
        };
        match message {
            Message::Bootstrapping => {
                if cursor.open.len() >= MAX_OPEN_RUNS {
                    let oldest = cursor.open.keys().next().cloned();
                    if let Some(oldest) = oldest {
                        cursor.open.remove(&oldest);
                    }
                }
                cursor
                    .open
                    .insert(run, message_at(line).unwrap_or(f64::NAN));
            }
            Message::Init => {
                let boot = cursor.open.remove(&run);
                let init = message_at(line);
                if let (Some(boot), Some(init)) = (boot, init) {
                    if init >= boot {
                        done.push(Bootstrap {
                            seconds: init - boot,
                        });
                    }
                }
            }
            Message::Other => {}
        }
    }
    done
}

enum Message {
    Bootstrapping,
    Init,
    Other,
}

/// The `run` id and what kind of `message=` a log line carries.
fn fields(line: &[u8]) -> Option<(String, Message)> {
    let line = std::str::from_utf8(line).ok()?;
    let run = line
        .split(' ')
        .find_map(|field| field.strip_prefix("run="))
        .filter(|run| !run.is_empty())?;
    let message = line.split_once(" message=")?.1;
    let kind = if message == "init" {
        Message::Init
    } else if message == "bootstrapping" || message.starts_with("bootstrapping ") {
        Message::Bootstrapping
    } else {
        Message::Other
    };
    Some((run.to_owned(), kind))
}

/// The line's `timestamp=` as seconds since the Unix epoch.
fn message_at(line: &[u8]) -> Option<f64> {
    let line = std::str::from_utf8(line).ok()?;
    let stamp = line
        .split(' ')
        .find_map(|field| field.strip_prefix("timestamp="))?;
    let time = chrono::DateTime::parse_from_rfc3339(stamp).ok()?;
    Some(time.timestamp() as f64 + f64::from(time.timestamp_subsec_millis()) / 1000.0)
}

/// Every `log/opencode.log` beside a store the usage readers know about.
#[must_use]
pub fn log_paths(dbs: &[PathBuf]) -> Vec<PathBuf> {
    dbs.iter()
        .filter_map(|db| db.parent().map(|dir| dir.join("log").join("opencode.log")))
        .collect()
}

/// The logs for a set of usage stores: beside each, plus every per-launch
/// log under `base` that has no store yet. De-duplicated by path.
#[must_use]
pub fn logs_for(dbs: Vec<PathBuf>, base: Option<&Path>) -> Vec<PathBuf> {
    let mut logs = log_paths(&dbs);
    if let Some(base) = base {
        logs.extend(crate::opencode_usage::native_launch_logs(base));
    }
    let mut seen = std::collections::HashSet::new();
    logs.retain(|log| seen.insert(log.clone()));
    logs
}

/// The logs on this host. An operator's `LOOM_OPENCODE_DB` narrows them to
/// that store's log, exactly as it narrows the usage readers.
#[must_use]
pub fn discovered_logs() -> Vec<PathBuf> {
    if let Some(pinned) =
        std::env::var_os(crate::opencode_usage::OPENCODE_DB_ENV).map(PathBuf::from)
    {
        return log_paths(&[pinned]);
    }
    logs_for(
        crate::opencode_usage::discover_opencode_dbs(None),
        crate::native_tools::provision::reap::default_base().as_deref(),
    )
}

/// The points one interval of `bootstraps` exports: nothing for an interval
/// that saw none, every bucket when it saw any.
#[must_use]
pub fn points(bootstraps: &[Bootstrap]) -> Vec<MetricPoint> {
    if bootstraps.is_empty() {
        return Vec::new();
    }
    let mut points = Vec::with_capacity(BUCKETS.len() + 3);
    for le in BUCKETS {
        let within = bootstraps.iter().filter(|b| b.seconds <= le).count();
        points.push(
            MetricPoint::int(
                MetricName::NativeOpencodeBootstrapBucket,
                i64::try_from(within).unwrap_or(i64::MAX),
            )
            .label("le", format!("{le}")),
        );
    }
    points.push(
        MetricPoint::int(
            MetricName::NativeOpencodeBootstrapBucket,
            i64::try_from(bootstraps.len()).unwrap_or(i64::MAX),
        )
        .label("le", INF_LABEL),
    );
    points.push(MetricPoint {
        name: MetricName::NativeOpencodeBootstrapSeconds,
        value: MetricValue::Double(bootstraps.iter().map(|b| b.seconds).sum()),
        labels: BTreeMap::new(),
    });
    points.push(MetricPoint {
        name: MetricName::NativeOpencodeBootstrapSecondsMax,
        value: MetricValue::Double(bootstraps.iter().map(|b| b.seconds).fold(0.0, f64::max)),
        labels: BTreeMap::new(),
    });
    points
}

/// Read every log once. Blocking: call from `spawn_blocking`.
fn sample(sampler: &mut Sampler) -> Vec<Bootstrap> {
    sampler.poll(discovered_logs())
}

/// Export every [`SAMPLE_INTERVAL`]. Pure async, no blocking call.
pub fn spawn_task() -> tokio::task::JoinHandle<()> {
    tokio::spawn(async {
        let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut since = chrono::Utc::now();
        let sampler = std::sync::Arc::new(std::sync::Mutex::new(Sampler::new()));
        loop {
            ticker.tick().await;
            let bootstraps = {
                let sampler = sampler.clone();
                tokio::task::spawn_blocking(move || {
                    sampler
                        .lock()
                        .ok()
                        .map(|mut s| sample(&mut s))
                        .unwrap_or_default()
                })
                .await
                .unwrap_or_default()
            };
            for bootstrap in &bootstraps {
                if bootstrap.seconds > SLOW_BOOTSTRAP {
                    log::warn!(
                        "opencode bootstrap took {:.1}s from bootstrapping to init (over \
                         {SLOW_BOOTSTRAP:.0}s): the start path waited on something, usually \
                         the plugin install's registry round-trip (#16377)",
                        bootstrap.seconds
                    );
                }
            }
            let now = chrono::Utc::now();
            if let Some(sink) = super::global_ops_sink() {
                sink.emit_metrics_since(points(&bootstraps), Some(since));
            }
            since = now;
        }
    })
}

#[cfg(test)]
mod tests;
