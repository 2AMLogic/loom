//! Host resource gauges (Issue #8860): memory, swap and worktree-volume
//! capacity, sampled on the `host.health` cadence and exported through
//! `metric.points`.
//!
//! CPU pressure is already exported from `host.health`
//! (`loom.host.cpu_idle_fraction`, `loom.host.load_per_core`). This adds the
//! byte-level readings a concurrency decision needs, following the same
//! "unknown != zero" rule as every other probe: an unmeasurable reading emits
//! no point, never a fabricated `0`.
//!
//! Sources, with no new crate dependency (the the former `ram_headroom` module
//! precedent): Linux reads `/proc/meminfo`; macOS uses `vm_stat` (free +
//! inactive pages, the `MemAvailable` analogue), `sysctl -n hw.memsize` and
//! `sysctl -n vm.swapusage`. The collector passes both disk readings from
//! [`crate::disk_headroom::sample_host_disks`] and reuses the worktree sample
//! for `host.health`.

use crate::disk_headroom::HostDiskSample;
use crate::telemetry::ops::{MetricName, MetricPoint};
use crate::tokens_pool::private_workspace::{reader_image, SeatVolumeSamples, SeatVolumeUsage};
use crate::tokens_pool::session_image;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// One host resource sample, in bytes. `None` = unmeasurable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostResources {
    pub memory_available: Option<u64>,
    pub memory_total: Option<u64>,
    pub swap_used: Option<u64>,
    pub swap_total: Option<u64>,
    pub worktree_volume_free: Option<u64>,
    pub worktree_volume_total: Option<u64>,
    pub root_volume_free: Option<u64>,
    pub root_volume_total: Option<u64>,
    pub root_volume_shared_with_worktree: Option<bool>,
}

impl HostResources {
    pub(super) fn emit_to(&self, sink: &super::OpsSink) {
        // A reader with the old metric vocabulary must be able to replay the first envelope.
        sink.emit_metrics(self.points());
        sink.emit_metrics(self.root_volume_points());
    }

    /// One gauge per measured legacy host-resource field (memory, swap, worktree volume).
    #[must_use]
    pub fn points(&self) -> Vec<MetricPoint> {
        [
            (MetricName::HostMemoryAvailableBytes, self.memory_available),
            (MetricName::HostMemoryTotalBytes, self.memory_total),
            (MetricName::HostSwapUsedBytes, self.swap_used),
            (MetricName::HostSwapTotalBytes, self.swap_total),
            (MetricName::HostWorktreeVolumeFreeBytes, self.worktree_volume_free),
            (MetricName::HostWorktreeVolumeTotalBytes, self.worktree_volume_total),
        ]
        .into_iter()
        .filter_map(|(name, value)| {
            Some(MetricPoint::int(name, i64::try_from(value?).unwrap_or(i64::MAX)))
        })
        .collect()
    }

    /// Root-filesystem gauges, emitted in their own `metric.points` batch so
    /// older readers that reject unknown `MetricName` variants retain the
    /// legacy host and worktree points.
    #[must_use]
    pub fn root_volume_points(&self) -> Vec<MetricPoint> {
        let mut points: Vec<MetricPoint> = [
            (MetricName::HostRootVolumeFreeBytes, self.root_volume_free),
            (MetricName::HostRootVolumeTotalBytes, self.root_volume_total),
        ]
        .into_iter()
        .filter_map(|(name, value)| {
            Some(MetricPoint::int(name, i64::try_from(value?).unwrap_or(i64::MAX)))
        })
        .collect();
        if let Some(shared) = self.root_volume_shared_with_worktree {
            points.push(MetricPoint::int(
                MetricName::HostRootVolumeSharedWithWorktree,
                i64::from(shared),
            ));
        }
        points
    }
}

/// Memory and swap from Linux `/proc/meminfo`, converted from the shared
/// parser's kB to bytes. Swap used is `SwapTotal - SwapFree`.
#[must_use]
pub fn parse_meminfo(contents: &str) -> HostResources {
    let m = crate::host_pressure::parse_meminfo(contents);
    let bytes = |kb: Option<u64>| kb.map(|kb| kb.saturating_mul(1024));
    let swap_total = bytes(m.swap_total_kb);
    HostResources {
        memory_available: bytes(m.mem_available_kb),
        memory_total: bytes(m.mem_total_kb),
        swap_used: swap_total
            .zip(bytes(m.swap_free_kb))
            .map(|(t, f)| t.saturating_sub(f)),
        swap_total,
        ..HostResources::default()
    }
}

/// Parse one `vm.swapusage` size such as `1024.50M` or `2.00G` into bytes.
fn parse_swap_size(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (number, unit) = raw.split_at(raw.find(|c: char| c.is_ascii_alphabetic())?);
    let multiplier = match unit {
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    // Truncation to whole bytes is intended; the input has two decimals.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((value * multiplier) as u64)
}

/// `(total, used)` swap bytes from macOS `sysctl -n vm.swapusage`, e.g.
/// `total = 2048.00M  used = 1024.50M  free = 1023.50M  (encrypted)`.
#[must_use]
pub fn parse_macos_swapusage(output: &str) -> Option<(u64, u64)> {
    let value = |label: &str| -> Option<u64> {
        let rest = &output[output.find(label)? + label.len()..];
        let rest = rest.trim_start().strip_prefix('=')?.trim_start();
        parse_swap_size(rest.split_whitespace().next()?)
    };
    Some((value("total")?, value("used")?))
}

#[cfg(target_os = "linux")]
fn sample_memory() -> HostResources {
    std::fs::read_to_string("/proc/meminfo")
        .map(|contents| parse_meminfo(&contents))
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn sysctl(name: &str) -> Option<String> {
    let output = std::process::Command::new("sysctl")
        .args(["-n", name])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Parse the free + inactive page counts from macOS `vm_stat` output.
///
/// `vm_stat` prints one `"<Label>:<spaces><count>."` line per stat; the
/// reclaimable-equivalent of Linux's `MemAvailable` is free + inactive pages
/// (inactive pages hold evictable content). Returns `None` when either field
/// is missing or malformed. (Moved here from the retired `ram_headroom`,
/// #12330.)
#[must_use]
pub fn parse_vm_stat_available_pages(output: &str) -> Option<u64> {
    let field = |label: &str| -> Option<u64> {
        let line = output.lines().find(|l| l.trim_start().starts_with(label))?;
        let value = line.rsplit(':').next()?.trim().trim_end_matches('.');
        value.parse().ok()
    };
    let free = field("Pages free")?;
    let inactive = field("Pages inactive")?;
    Some(free + inactive)
}

#[cfg(target_os = "macos")]
fn sample_memory() -> HostResources {
    let page_size: Option<u64> = sysctl("hw.pagesize").and_then(|v| v.parse().ok());
    let pages = std::process::Command::new("vm_stat")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_vm_stat_available_pages(&String::from_utf8_lossy(&o.stdout)));
    let swap = sysctl("vm.swapusage").and_then(|v| parse_macos_swapusage(&v));
    HostResources {
        memory_available: pages.zip(page_size).map(|(p, s)| p.saturating_mul(s)),
        memory_total: sysctl("hw.memsize").and_then(|v| v.parse().ok()),
        swap_used: swap.map(|(_, used)| used),
        swap_total: swap.map(|(total, _)| total),
        ..HostResources::default()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sample_memory() -> HostResources {
    HostResources::default()
}

/// Sample memory and swap, and combine them with the worktree-volume and `/`
/// readings the caller already probed. Blocking (subprocesses on macOS): call
/// from `spawn_blocking`.
#[must_use]
pub fn sample(disks: HostDiskSample) -> HostResources {
    let memory = sample_memory();
    HostResources {
        memory_available: memory.memory_available,
        memory_total: memory.memory_total,
        swap_used: memory.swap_used,
        swap_total: memory.swap_total,
        ..HostResources::from(disks)
    }
}

/// The disk gauges of one probe sample; memory fields stay unmeasured.
impl From<HostDiskSample> for HostResources {
    fn from(disks: HostDiskSample) -> Self {
        HostResources {
            worktree_volume_free: disks.worktree_free,
            worktree_volume_total: disks.worktree_total,
            root_volume_free: disks.root_free,
            root_volume_total: disks.root_total,
            root_volume_shared_with_worktree: disks.root_shared_with_worktree,
            ..HostResources::default()
        }
    }
}

/// Sample and export, when an ops sink is registered. Async so the collector
/// can await it; the memory probes run on the blocking pool.
pub async fn record(disks: HostDiskSample) {
    let Some(sink) = super::global_ops_sink() else {
        return;
    };
    if let Ok(resources) = tokio::task::spawn_blocking(move || sample(disks)).await {
        resources.emit_to(sink);
    }
}

pub(super) fn seat_volume_points(sample: SeatVolumeUsage) -> Vec<MetricPoint> {
    let mut points: Vec<_> = sample
        .seats
        .into_iter()
        .map(|(account, bytes)| {
            MetricPoint::int(MetricName::HostCodexWorkspaceVolumeUsedBytes, bytes)
                .label("account", account)
        })
        .collect();
    if let Some(total) = sample.total {
        points.push(MetricPoint::int(MetricName::HostCodexWorkspaceVolumeTotalUsedBytes, total));
    }
    points
}

/// Rotate bounded volume reads off the collector and skip a tick if a
/// preceding walk is still in progress. `interval` is the cadence the
/// collector schedules walks at (#17497); it bounds how long a retained
/// reading may back the rolling host total, one full rotation.
pub(crate) struct SeatVolumeSampler {
    interval: Duration,
    active: Option<tokio::task::JoinHandle<SeatVolumeSamples>>,
    /// Test seam: every walk reports the interval it hands the sampler.
    #[cfg(test)]
    walks: Option<Arc<SeatVolumeWalks>>,
}

/// What the walks a test's sampler started handed to `sample_configured`.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct SeatVolumeWalks {
    pub(crate) started: std::sync::Mutex<Vec<Duration>>,
    pub(crate) finished: std::sync::atomic::AtomicUsize,
}

impl SeatVolumeSampler {
    pub(crate) fn new(interval: Duration) -> Self {
        SeatVolumeSampler {
            interval,
            active: None,
            #[cfg(test)]
            walks: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn observe_walks(&mut self, walks: Arc<SeatVolumeWalks>) {
        self.walks = Some(walks);
    }

    /// Sample one seat unless the preceding walk is still in progress. The
    /// ops sink is the collector's to resolve: it is process-global state
    /// this sampler would otherwise look up on every tick.
    pub(crate) async fn record_if_due(
        &mut self,
        sink: Option<super::OpsSink>,
        workspace_root: &Path,
    ) {
        if self.active.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let Some(sink) = sink else {
            return;
        };
        // The task is finished here, so awaiting it only recovers the rolling samples.
        let mut samples = match self.active.take() {
            Some(task) => task.await.unwrap_or_else(|_| {
                log::warn!(
                    "private workspace volume sampling task failed and lost its retained readings"
                );
                SeatVolumeSamples::default()
            }),
            None => SeatVolumeSamples::default(),
        };
        let workspace_root = workspace_root.to_path_buf();
        let interval = self.interval;
        #[cfg(test)]
        let walks = self.walks.clone();
        self.active = Some(tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(walks) = &walks {
                if let Ok(mut started) = walks.started.lock() {
                    started.push(interval);
                }
            }
            let config = session_image::read_session_image_config(&workspace_root);
            if let Some(usage) = samples.sample_configured(interval, config, reader_image) {
                sink.emit_metrics(seat_volume_points(usage));
            }
            #[cfg(test)]
            if let Some(walks) = &walks {
                walks
                    .finished
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
            }
            samples
        }));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod seat_volume_tests {
    use super::*;
    use crate::observability::queue::QueueSink;
    use crate::telemetry::TelemetryEnvelope;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A root whose session image configuration is refused, so a walk started
    /// against it returns before its first Docker request.
    fn unmeasurable_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
        std::fs::write(
            dir.path().join(".loom").join("config.json"),
            r#"{"accounts":{"session":{"image":"loom-worker-session:latest"}}}"#,
        )
        .unwrap();
        dir
    }

    #[derive(Default)]
    struct CountingQueue(AtomicUsize);

    impl QueueSink for CountingQueue {
        fn offer(&self, _: TelemetryEnvelope) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }

        fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()> {
            self.offer(envelope);
            Ok(())
        }
    }

    fn active_id(sampler: &SeatVolumeSampler) -> Option<tokio::task::Id> {
        sampler.active.as_ref().map(tokio::task::JoinHandle::id)
    }

    /// #17497: a tick that finds a walk still in progress starts no second
    /// one, and the first tick after a walk has ended starts exactly one new
    /// walk rather than a burst.
    #[tokio::test]
    async fn a_walk_in_progress_keeps_the_tick_from_starting_another() {
        let root = unmeasurable_root();
        let queue = Arc::new(CountingQueue::default());
        let sink = super::super::OpsSink::new(queue.clone(), "host-a");
        let mut sampler = SeatVolumeSampler::new(Duration::from_secs(900));
        async fn tick(sampler: &mut SeatVolumeSampler, sink: &super::super::OpsSink, root: &Path) {
            sampler.record_if_due(Some(sink.clone()), root).await;
        }

        // Without an ops sink nothing is walked and no task is kept.
        sampler.record_if_due(None, root.path()).await;
        assert!(sampler.active.is_none());

        sampler.active = Some(tokio::spawn(std::future::pending::<SeatVolumeSamples>()));
        let walking = active_id(&sampler);
        for _ in 0..3 {
            tick(&mut sampler, &sink, root.path()).await;
            assert_eq!(active_id(&sampler), walking, "a second walk started");
        }
        assert_eq!(queue.0.load(Ordering::Relaxed), 0);

        // Once that walk has ended, the next tick starts exactly one new one.
        sampler.active.as_mut().unwrap().abort();
        while !sampler.active.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        let ended = active_id(&sampler);
        tick(&mut sampler, &sink, root.path()).await;
        let next = active_id(&sampler);
        assert!(next.is_some());
        assert_ne!(next, ended);
        sampler.active.take().unwrap().await.unwrap();
        assert_eq!(queue.0.load(Ordering::Relaxed), 0, "an unmeasurable seat emits no point");
    }
}
