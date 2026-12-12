//! Host status sampler (#12112, slice a of #11809).
//!
//! Samples CPU, memory, disk and network on a fixed interval, filters each raw
//! series with a first-order EWMA, and returns a
//! [`HostStatusRecord`](crate::telemetry::kinds::host_status::HostStatusRecord)
//! for the OTLP gauge export. The latest record is published for
//! [`latest_raw`] readers (role-span attributes, #12113); admission is a later
//! slice.
//!
//! The sampler is split so the arithmetic is testable without an OS:
//! [`read_os`] turns the platform into a [`Readings`], and
//! [`HostStatusSampler::step`] turns successive `Readings` into a record.
//!
//! **Absent is never zero** (the [`crate::host_pressure`] rule): a reading that
//! failed, a counter that reset and the first tick of any rate are `None`, the
//! signal is missing from the record, and the filter keeps its state instead
//! of being fed a fake zero.
//!
//! Platforms: Linux reads every signal. macOS reads load, memory pressure,
//! swap and volume space; CPU utilisation (`iostat` blocks for a second), disk
//! I/O and network counters have no cheap non-blocking source there and stay
//! absent. GPU (NVIDIA, via `nvidia-smi`) is Linux-only and absent on any host
//! without the binary or a listed GPU.
//!
//! Beside the host-wide signals, each tick reads the daemon's own resident set
//! size ([`current_rss_bytes`], #16592) and carries it on the record
//! unfiltered: one process, one instantaneous value, so there is no EWMA to
//! keep across a failed read.
//!
//! The same tick reads two task counts (#17313), so a refused thread
//! (`EAGAIN`) can be timed and placed: the daemon's own thread count
//! ([`current_threads`]) says whether the daemon itself grew, and the tasks
//! charged to the invoking user's systemd slice ([`user_slice_tasks`]) count
//! every process and thread that user runs, the daemon and each agent subtree
//! under it included. Both ride the record beside the RSS, unfiltered.
//!
//! Neither is the ceiling that refused the threads on loom-crew-5, though: the
//! daemon's own unit cgroup (`loom-daemon.service`, `TasksMax`) holds the agent
//! subtrees and was pinned at its `pids.max` while the user slice sat far
//! below its own. So the tick also reads that cgroup's counters (#17325) —
//! `pids.current`, `pids.max` and the `max` line of `pids.events` — for the
//! cgroup `/proc/self/cgroup` resolves to ([`daemon_unit_pids`]).
//!
//! Each tick also accumulates the CPU packages' energy (Issue #17238). On
//! Linux, [`read_package_energy`] reads the counter of every top-level
//! `intel-rapl:<n>` zone under `/sys/class/powercap`, once per package (the
//! `core`, `uncore` and `dram` subzones are parts of a package, not more
//! packages), and [`CpuEnergy`] turns successive readings into one cumulative
//! total in joules that never decreases while the daemon runs.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use chrono::Utc;

use crate::telemetry::kinds::host_status::{
    HostStatusRecord, SignalScope, SignalSpec, VolumeStatus, SIGNALS,
};

/// The closed label of the only volume sampled in this slice.
pub const WORKTREE_VOLUME: &str = "worktree_root";

/// Sampler configuration. The EWMA time constants live in
/// [`SIGNALS`] (one per signal, stated in each filtered gauge's name), so the
/// defaults here are the whole configuration: an override would make a gauge
/// name lie about its constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostStatusConfig {
    /// Time between samples.
    pub interval: Duration,
}

impl Default for HostStatusConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(5),
        }
    }
}

impl HostStatusConfig {
    /// The time constant of `key`, from [`SIGNALS`].
    #[must_use]
    pub fn tau_secs(key: &str) -> Option<u64> {
        spec(key).map(|s| s.tau_secs)
    }
}

fn spec(key: &str) -> Option<&'static SignalSpec> {
    SIGNALS.iter().find(|s| s.key == key)
}

/// Cumulative CPU jiffies, as `/proc/stat`'s aggregate line gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuCounters {
    /// Idle plus iowait jiffies.
    pub idle: u64,
    /// All jiffies.
    pub total: u64,
}

/// Cumulative disk counters, summed over whole disks (busiest disk for time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskCounters {
    /// Bytes read since boot, over whole disks.
    pub read_bytes: u64,
    /// Bytes written since boot, over whole disks.
    pub write_bytes: u64,
    /// Per whole disk, milliseconds with I/O in flight since boot.
    pub io_ms_max: u64,
}

/// Cumulative network counters over non-loopback interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetCounters {
    /// Bytes received since boot.
    pub rx_bytes: u64,
    /// Bytes transmitted since boot.
    pub tx_bytes: u64,
}

/// GPU readings aggregated over every NVIDIA GPU on the host.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuReadings {
    /// Highest utilisation across GPUs, as a fraction (0..1).
    pub utilisation: f64,
    /// Memory in use, summed over GPUs.
    pub mem_used_bytes: u64,
    /// Total memory, summed over GPUs.
    pub mem_total_bytes: u64,
}

/// One CPU package's energy counter, as a Linux powercap zone exposes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackageEnergy {
    /// `energy_uj`: the package's cumulative energy in microjoules since the
    /// counter's epoch, wrapping within [`PackageEnergy::max_energy_range_uj`].
    pub energy_uj: u64,
    /// `max_energy_range_uj`: the counter's wrap range in microjoules.
    pub max_energy_range_uj: u64,
}

/// One tick's raw OS readings. `None` is "could not read", never zero.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Readings {
    /// Cumulative CPU time.
    pub cpu: Option<CpuCounters>,
    /// 1-minute load average per logical core.
    pub load_per_core: Option<f64>,
    /// Physical memory in use.
    pub mem_used_bytes: Option<u64>,
    /// Memory available without reclaim.
    pub mem_available_bytes: Option<u64>,
    /// Memory pressure grade (0 none, 1 some, 2 full).
    pub mem_pressure_grade: Option<u64>,
    /// Swap in use.
    pub swap_used_bytes: Option<u64>,
    /// Cumulative disk counters.
    pub disk: Option<DiskCounters>,
    /// Cumulative network counters.
    pub net: Option<NetCounters>,
    /// Free bytes of the worktree-root volume.
    pub volume_free_bytes: Option<u64>,
    /// Aggregate GPU readings; `None` on a host without a readable GPU.
    pub gpu: Option<GpuReadings>,
    /// Resident set size of this daemon process ([`current_rss_bytes`]).
    pub daemon_rss_bytes: Option<u64>,
    /// Thread count of this daemon process ([`current_threads`]).
    pub daemon_threads: Option<u64>,
    /// Tasks charged to the invoking user's systemd slice
    /// ([`user_slice_tasks`]).
    pub user_slice_tasks: Option<u64>,
    /// `pids.current` of the daemon's own cgroup ([`daemon_unit_pids`]).
    pub daemon_unit_pids_current: Option<u64>,
    /// `pids.max` of the daemon's own cgroup; absent when unlimited.
    pub daemon_unit_pids_max: Option<u64>,
    /// The `max` counter of the daemon's own cgroup `pids.events`.
    pub daemon_unit_pids_events_max: Option<u64>,
    /// Every CPU package zone (`intel-rapl:<n>`, Linux powercap), keyed by
    /// zone name. `None` when the platform exposes none or any of them is
    /// unreadable: a sum over some of the packages would under-report the
    /// host, so the tick has no reading rather than a partial one.
    pub cpu_package_energy: Option<BTreeMap<String, PackageEnergy>>,
}

/// No CPU package draws more than this many watts. It bounds what one tick
/// may read as a counter wrap: anything larger is a reset, whose interval
/// adds nothing. Well above any shipping server socket's rating, and low
/// enough that a reset is only mistaken for a wrap while the counter sits in
/// the last few kilojoules of its range.
const MAX_PACKAGE_WATTS: f64 = 1000.0;

/// The CPU-package energy accumulator: successive per-zone counter readings
/// become one cumulative total that never decreases while the daemon runs.
#[derive(Debug, Default)]
struct CpuEnergy {
    /// The cumulative total in microjoules; `None` until the first read.
    total_uj: Option<u128>,
    /// The previous tick's counter and range per zone. A zone missing here was
    /// not read on the immediately preceding tick and has no baseline.
    prev: BTreeMap<String, (u64, u64)>,
    /// The previous tick's time on the sampler's clock.
    prev_t: Option<f64>,
}

impl CpuEnergy {
    /// Folds one tick's zone readings, taken at `t` seconds on the sampler's
    /// clock, into the cumulative total in joules. `None` when no package was
    /// readable: no point, never a zero.
    fn step(&mut self, zones: Option<&BTreeMap<String, PackageEnergy>>, t: f64) -> Option<f64> {
        let Some(zones) = zones.filter(|zones| !zones.is_empty()) else {
            // Nothing readable: no point, and no baseline for the next tick,
            // whose counter cannot be proven to have run on through the gap.
            self.prev.clear();
            self.prev_t = None;
            return None;
        };
        let dt = self.prev_t.map(|prev_t| t - prev_t).filter(|dt| *dt > 0.0);
        let mut total = self.total_uj.unwrap_or_else(|| {
            // First read: the counters themselves, once per package.
            zones.values().map(|z| u128::from(z.energy_uj)).sum()
        });
        for (name, zone) in zones {
            if let Some((prev_uj, prev_range)) = self.prev.get(name) {
                if let Some(d) = dt.and_then(|dt| counter_delta(*zone, *prev_uj, *prev_range, dt)) {
                    total += u128::from(d);
                }
            }
        }
        self.total_uj = Some(total);
        self.prev = zones
            .iter()
            .map(|(name, z)| (name.clone(), (z.energy_uj, z.max_energy_range_uj)))
            .collect();
        self.prev_t = Some(t);
        Some(uj_to_joules(total))
    }
}

/// Microjoules to joules.
fn uj_to_joules(uj: u128) -> f64 {
    uj as f64 / 1e6
}

/// The energy one package consumed between two consecutive reads of its
/// counter, `prev_uj` (then of range `prev_range_uj`) and `now`, in
/// microjoules. `None` when the counter's continuity was lost and the
/// interval must add nothing rather than a guess: the zone now reports
/// another range (a different counter under the same name), or it decreased
/// by more than a wrap can explain. A decrease is a wrap at the range only
/// when the energy it implies is at most [`MAX_PACKAGE_WATTS`] sustained over
/// `dt` seconds; a reset is otherwise indistinguishable from a wrap, and this
/// bound is what keeps one from becoming a power spike.
fn counter_delta(now: PackageEnergy, prev_uj: u64, prev_range_uj: u64, dt: f64) -> Option<u64> {
    if now.max_energy_range_uj != prev_range_uj {
        return None;
    }
    if now.energy_uj >= prev_uj {
        return Some(now.energy_uj - prev_uj);
    }
    let wrapped = prev_range_uj
        .checked_sub(prev_uj)?
        .checked_add(now.energy_uj)?;
    (uj_to_joules(u128::from(wrapped)) <= MAX_PACKAGE_WATTS * dt).then_some(wrapped)
}

/// One EWMA filter. A signal that goes unread for longer than
/// [`RESEED_TAUS`] time constants is re-seeded instead of blended with state
/// that old.
#[derive(Debug, Default, Clone, Copy)]
struct Ewma {
    value: f64,
    at: Option<f64>,
}

/// A reading after this many time constants of silence starts a fresh filter.
const RESEED_TAUS: f64 = 5.0;

impl Ewma {
    /// Feed `x` observed at `t` (seconds on the sampler's clock). Returns the
    /// filtered value, or `None` for an absent or non-finite reading, leaving
    /// the state untouched.
    fn update(&mut self, x: Option<f64>, t: f64, tau: f64) -> Option<f64> {
        let x = x.filter(|v| v.is_finite())?;
        let y = match self.at {
            Some(at) if t - at <= RESEED_TAUS * tau => {
                let alpha = 1.0 - (-(t - at).max(0.0) / tau).exp();
                self.value + alpha * (x - self.value)
            }
            _ => x,
        };
        self.value = y;
        self.at = Some(t);
        Some(y)
    }
}

/// The previous tick's counters and the instant they were read.
#[derive(Debug, Clone, Copy)]
struct Prev {
    t: f64,
    cpu: Option<CpuCounters>,
    disk: Option<DiskCounters>,
    net: Option<NetCounters>,
    volume_free_bytes: Option<u64>,
}

/// Stateful sampler: the filters and the previous counters.
#[derive(Debug, Default)]
pub struct HostStatusSampler {
    config: HostStatusConfig,
    host_filters: HashMap<&'static str, Ewma>,
    volume_filters: HashMap<&'static str, Ewma>,
    prev: Option<Prev>,
    cpu_energy: CpuEnergy,
}

/// The most recent record the collector tick produced (#12113).
static LATEST: Mutex<Option<HostStatusRecord>> = Mutex::new(None);

/// Store `record` as the latest, for [`latest_raw`] readers such as the
/// role-span host attributes.
pub fn publish(record: &HostStatusRecord) {
    *LATEST.lock().unwrap_or_else(PoisonError::into_inner) = Some(record.clone());
}

/// The latest record's raw value for `key`. `None` when no record has been
/// published yet or the record has no such signal (absent is never zero).
#[must_use]
pub fn latest_raw(key: &str) -> Option<f64> {
    LATEST
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|r| r.raw.get(key).copied())
}

/// The latest record's filtered (EWMA) value for `key`: the one smoothed source
/// admission-side readers use (#12114). `None` when no record has been
/// published yet or the filter has not been fed this signal (absent is never
/// zero), so a caller keeps its unreadable-sample path for it.
#[must_use]
pub fn latest_filtered(key: &str) -> Option<f64> {
    LATEST
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|r| r.filtered.get(key).copied())
}

/// Filtered 1-minute load per logical core, the admission-side load reading.
#[must_use]
pub fn filtered_load_per_core() -> Option<f64> {
    latest_filtered("cpu_load_per_core")
}

/// Filtered 1-minute load average (`load_per_core` times `ncpu`), for the
/// callers that compare a raw load to a per-core threshold themselves.
#[must_use]
pub fn filtered_loadavg_1m(ncpu: usize) -> Option<f64> {
    filtered_load_per_core().map(|lpc| lpc * ncpu as f64)
}

/// [`filtered_load_per_core`], falling back to the raw per-core read while no
/// record is published. The sampler tick runs inside the observability
/// collector, which is not spawned on hosts with observability disabled or no
/// exporter, so admission readers must behave as they did before #12114 there
/// rather than go dark.
#[must_use]
pub fn load_per_core_or_raw() -> Option<f64> {
    filtered_load_per_core().or_else(crate::cpu_headroom::load_per_core)
}

/// [`filtered_loadavg_1m`] with the raw-read fallback of [`load_per_core_or_raw`].
#[must_use]
pub fn loadavg_1m_or_raw(ncpu: usize) -> Option<f64> {
    filtered_loadavg_1m(ncpu).or_else(crate::cpu_headroom::read_loadavg_1m)
}

/// Filtered CPU idle fraction (`1 - cpu_utilisation`), clamped to `0..=1`.
#[must_use]
pub fn filtered_cpu_idle_fraction() -> Option<f64> {
    latest_filtered("cpu_utilisation").map(|u| (1.0 - u).clamp(0.0, 1.0))
}

/// Serialises the tests that publish to the one global slot.
#[cfg(test)]
pub static TEST_SLOT: Mutex<()> = Mutex::new(());

/// Drop the published record (tests share the one global slot).
#[cfg(test)]
pub fn clear_latest() {
    *LATEST.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// `now - prev` over a cumulative counter, `None` when it went backwards (a
/// reboot or a reset) so the tick has no rate rather than a nonsense one.
fn delta(now: u64, prev: u64) -> Option<u64> {
    now.checked_sub(prev)
}

impl HostStatusSampler {
    /// A sampler with `config`.
    #[must_use]
    pub fn new(config: HostStatusConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// The configured sampling interval.
    #[must_use]
    pub fn interval(&self) -> Duration {
        self.config.interval
    }

    /// Fold one tick's `readings`, taken at `t` seconds on the sampler's
    /// clock, into a record. The first tick has no rates and seeds the
    /// filters with the instantaneous readings.
    pub fn step(&mut self, readings: &Readings, t: f64) -> HostStatusRecord {
        let prev = self.prev;
        let dt = prev.map(|p| t - p.t).filter(|dt| *dt > 0.0);
        let per_sec = |d: Option<u64>| dt.zip(d).map(|(dt, d)| d as f64 / dt);

        let mut raw: BTreeMap<&'static str, f64> = BTreeMap::new();
        let mut put = |key: &'static str, v: Option<f64>| {
            if let Some(v) = v.filter(|v| v.is_finite()) {
                raw.insert(key, v);
            }
        };

        if let (Some(now), Some(p)) = (readings.cpu, prev.and_then(|p| p.cpu)) {
            let total = delta(now.total, p.total);
            let idle = delta(now.idle, p.idle);
            if let (Some(total), Some(idle)) = (total, idle) {
                if total > 0 {
                    put(
                        "cpu_utilisation",
                        Some((1.0 - idle as f64 / total as f64).clamp(0.0, 1.0)),
                    );
                }
            }
        }
        put("cpu_load_per_core", readings.load_per_core);
        put("mem_used_bytes", readings.mem_used_bytes.map(|v| v as f64));
        put("mem_available_bytes", readings.mem_available_bytes.map(|v| v as f64));
        put("mem_pressure_grade", readings.mem_pressure_grade.map(|v| v as f64));
        put("swap_used_bytes", readings.swap_used_bytes.map(|v| v as f64));
        if let (Some(now), Some(p)) = (readings.disk, prev.and_then(|p| p.disk)) {
            put("disk_read_bytes_per_sec", per_sec(delta(now.read_bytes, p.read_bytes)));
            put("disk_write_bytes_per_sec", per_sec(delta(now.write_bytes, p.write_bytes)));
            put(
                "disk_io_busy",
                per_sec(delta(now.io_ms_max, p.io_ms_max))
                    .map(|ms_per_s| (ms_per_s / 1000.0).clamp(0.0, 1.0)),
            );
        }
        if let (Some(now), Some(p)) = (readings.net, prev.and_then(|p| p.net)) {
            put("net_rx_bytes_per_sec", per_sec(delta(now.rx_bytes, p.rx_bytes)));
            put("net_tx_bytes_per_sec", per_sec(delta(now.tx_bytes, p.tx_bytes)));
        }

        if let Some(gpu) = readings.gpu {
            put("gpu_utilisation", Some(gpu.utilisation));
            put("gpu_mem_used_bytes", Some(gpu.mem_used_bytes as f64));
            put("gpu_mem_total_bytes", Some(gpu.mem_total_bytes as f64));
        }

        // Volume: fill rate is the fall in free bytes (positive while
        // filling); a volume that is not filling has no time-to-full, not an
        // infinite one.
        let mut vol_raw: BTreeMap<&'static str, f64> = BTreeMap::new();
        if let Some(free) = readings.volume_free_bytes {
            vol_raw.insert("vol_free_bytes", free as f64);
            if let (Some(dt), Some(pf)) = (dt, prev.and_then(|p| p.volume_free_bytes)) {
                let rate = (pf as f64 - free as f64) / dt;
                vol_raw.insert("vol_fill_rate_bytes_per_sec", rate.max(0.0));
            }
        }
        if let Some(ttf) = time_to_full(&vol_raw, "vol_free_bytes", "vol_fill_rate_bytes_per_sec") {
            vol_raw.insert("vol_time_to_full_secs", ttf);
        }

        let mut filtered = BTreeMap::new();
        for s in SIGNALS.iter().filter(|s| s.scope == SignalScope::Host) {
            let f = self.host_filters.entry(s.key).or_default();
            if let Some(y) = f.update(raw.get(s.key).copied(), t, s.tau_secs as f64) {
                filtered.insert(s.key.to_string(), y);
            }
        }
        let mut vol_filtered: BTreeMap<String, f64> = BTreeMap::new();
        for s in SIGNALS.iter().filter(|s| s.scope == SignalScope::Volume) {
            if s.key == "vol_time_to_full_secs" {
                continue; // derived below from the filtered free space and rate
            }
            let f = self.volume_filters.entry(s.key).or_default();
            if let Some(y) = f.update(vol_raw.get(s.key).copied(), t, s.tau_secs as f64) {
                vol_filtered.insert(s.key.to_string(), y);
            }
        }
        if let Some(ttf) = time_to_full_owned(&vol_filtered) {
            vol_filtered.insert("vol_time_to_full_secs".to_string(), ttf);
        }

        self.prev = Some(Prev {
            t,
            cpu: readings.cpu,
            disk: readings.disk,
            net: readings.net,
            volume_free_bytes: readings.volume_free_bytes,
        });

        let volumes = if vol_raw.is_empty() {
            Vec::new()
        } else {
            vec![VolumeStatus {
                volume: WORKTREE_VOLUME.to_string(),
                raw: vol_raw
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
                filtered: vol_filtered,
            }]
        };
        HostStatusRecord {
            captured_at: Utc::now(),
            interval_secs: self.config.interval.as_secs(),
            raw: raw.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            filtered,
            volumes,
            daemon_rss_bytes: readings.daemon_rss_bytes,
            daemon_threads: readings.daemon_threads,
            user_slice_tasks: readings.user_slice_tasks,
            daemon_unit_pids_current: readings.daemon_unit_pids_current,
            daemon_unit_pids_max: readings.daemon_unit_pids_max,
            daemon_unit_pids_events_max: readings.daemon_unit_pids_events_max,
            cpu_package_energy_joules: self
                .cpu_energy
                .step(readings.cpu_package_energy.as_ref(), t),
        }
    }
}

fn time_to_full(m: &BTreeMap<&'static str, f64>, free: &str, rate: &str) -> Option<f64> {
    let (free, rate) = (*m.get(free)?, *m.get(rate)?);
    (rate > 0.0).then(|| free / rate)
}

fn time_to_full_owned(m: &BTreeMap<String, f64>) -> Option<f64> {
    let (free, rate) = (*m.get("vol_free_bytes")?, *m.get("vol_fill_rate_bytes_per_sec")?);
    (rate > 0.0).then(|| free / rate)
}

/// Read every signal the platform can give. Blocking: a handful of small
/// `/proc` reads, the powercap zone files and one `statvfs` on Linux; run it
/// under `spawn_blocking`.
#[must_use]
pub fn read_os(workspace_root: &Path) -> Readings {
    let pressure = crate::host_pressure::sample();
    let mem_used = pressure
        .mem_total_bytes
        .zip(pressure.mem_available_bytes)
        .and_then(|(total, avail)| total.checked_sub(avail));
    let unit = daemon_unit_pids();
    Readings {
        cpu: read_cpu(),
        load_per_core: crate::cpu_headroom::load_per_core(),
        mem_used_bytes: mem_used,
        mem_available_bytes: pressure.mem_available_bytes,
        mem_pressure_grade: pressure
            .memory_pressure
            .map(crate::host_pressure::MemoryPressure::grade),
        swap_used_bytes: pressure.swap_used_bytes,
        disk: read_disk(),
        net: read_net(),
        volume_free_bytes: volume_free_bytes(&workspace_root.join(".loom").join("worktrees")),
        gpu: read_gpu(),
        daemon_rss_bytes: current_rss_bytes(),
        daemon_threads: current_threads(),
        user_slice_tasks: user_slice_tasks(),
        daemon_unit_pids_current: unit.current,
        daemon_unit_pids_max: unit.max,
        daemon_unit_pids_events_max: unit.events_max,
        cpu_package_energy: read_cpu_package_energy(),
    }
}

#[cfg(target_os = "linux")]
fn read_cpu_package_energy() -> Option<BTreeMap<String, PackageEnergy>> {
    read_package_energy(Path::new("/sys/class/powercap"))
}

#[cfg(not(target_os = "linux"))]
fn read_cpu_package_energy() -> Option<BTreeMap<String, PackageEnergy>> {
    None
}

/// Whether `name` is a top-level RAPL package zone, `intel-rapl:<n>`. The
/// controller entry `intel-rapl`, the child domains `intel-rapl:<n>:<m>`
/// (`core`, `uncore`, `dram`) and other drivers' zones are not.
fn is_package_zone(name: &str) -> bool {
    name.strip_prefix("intel-rapl:")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// The CPU package zones under a Linux powercap class directory (as
/// `/sys/class/powercap`): every top-level `intel-rapl:<n>` zone whose
/// `energy_uj` and `max_energy_range_uj` both read, keyed by zone name.
/// `None` when there is none, or any of them is unreadable: the host's
/// package energy is all of its packages or no reading.
#[must_use]
pub fn read_package_energy(class_dir: &Path) -> Option<BTreeMap<String, PackageEnergy>> {
    let zones: BTreeMap<String, PackageEnergy> = std::fs::read_dir(class_dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_package_zone(name))
        .map(|name| read_zone(&class_dir.join(&name)).map(|zone| (name, zone)))
        .collect::<Option<_>>()?;
    (!zones.is_empty()).then_some(zones)
}

fn read_zone(zone_dir: &Path) -> Option<PackageEnergy> {
    let energy_uj = read_uj(&zone_dir.join("energy_uj"))?;
    let max_energy_range_uj = read_uj(&zone_dir.join("max_energy_range_uj")).filter(|r| *r > 0)?;
    Some(PackageEnergy {
        energy_uj,
        max_energy_range_uj,
    })
}

/// One sysfs counter file, a decimal `u64` with the kernel's trailing
/// newline. `None` when it is missing, unreadable or malformed.
fn read_uj(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Free bytes (`f_bavail * f_frsize`) of the volume holding `path`, walking up
/// to the nearest existing ancestor. `None` when `statvfs` fails.
#[must_use]
pub fn volume_free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let probe = path.ancestors().find(|p| p.exists())?;
    let c = std::ffi::CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c` is a valid NUL-terminated path and `st` is a valid out
    // pointer; `statvfs` fully initialises it when it returns 0.
    let rc = unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `statvfs` returned 0, so the struct is initialised.
    let st = unsafe { st.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

#[cfg(target_os = "linux")]
fn read_cpu() -> Option<CpuCounters> {
    let s = crate::cpu_headroom::sample_proc_stat_cpu()?;
    Some(CpuCounters {
        idle: s.idle,
        total: s.total,
    })
}

#[cfg(not(target_os = "linux"))]
fn read_cpu() -> Option<CpuCounters> {
    None
}

#[cfg(target_os = "linux")]
fn read_disk() -> Option<DiskCounters> {
    let text = std::fs::read_to_string("/proc/diskstats").ok()?;
    parse_diskstats(&text, |name| Path::new("/sys/block").join(name).exists())
}

#[cfg(not(target_os = "linux"))]
fn read_disk() -> Option<DiskCounters> {
    None
}

#[cfg(target_os = "linux")]
fn read_net() -> Option<NetCounters> {
    let text = std::fs::read_to_string("/proc/net/dev").ok()?;
    parse_net_dev(&text)
}

#[cfg(not(target_os = "linux"))]
fn read_net() -> Option<NetCounters> {
    None
}

/// Resident set size of the calling process — the daemon itself, by its own
/// PID — in bytes. `None` when the platform could not report it: an absent
/// reading is never turned into `0`, nor replaced by a stand-in such as the
/// host's memory use or a child's peak. Read on every host-status tick
/// (#16592); any in-process caller that needs the daemon's current RSS may
/// call it directly, exporter or not.
#[must_use]
pub fn current_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| parse_vm_rss_bytes(&status))
    }
    #[cfg(target_os = "macos")]
    {
        current_rss_bytes_macos()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// `VmRSS` from a `/proc/<pid>/status` body, KiB converted to bytes. `None`
/// when the body has no `VmRSS` line (a zombie's, or a kernel that hides it),
/// the line does not read `<kib> kB`, or the conversion would overflow `u64`:
/// an unreadable sample is absent, not wrapped.
#[must_use]
pub fn parse_vm_rss_bytes(status: &str) -> Option<u64> {
    let mut fields = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace();
    match (fields.next(), fields.next()) {
        (Some(kib), Some("kB")) => kib.parse::<u64>().ok()?.checked_mul(1024),
        _ => None,
    }
}

/// Thread count of the calling process — the daemon itself, the calling
/// thread included — from `Threads` in `/proc/self/status`. `None` when the
/// platform has no such file (not Linux) or the body does not report the
/// count: an absent reading is never turned into `0`. Read on every
/// host-status tick (#17313); any in-process caller that needs the daemon's
/// current thread count may call it directly, exporter or not.
#[must_use]
pub fn current_threads() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| parse_threads(&status))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// `Threads` from a `/proc/<pid>/status` body: the process's thread count as
/// it is. `None` when the body has no `Threads` line (an empty read), or the
/// line is not that one non-negative integer: an unreadable sample is absent,
/// not `0`.
#[must_use]
pub fn parse_threads(status: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))?
        .trim()
        .parse()
        .ok()
}

/// The invoking user's systemd slice (`user-<uid>.slice`) under the cgroup v2
/// mount `cgroup_root`.
#[must_use]
pub fn user_slice_dir_in(cgroup_root: &Path, uid: u32) -> PathBuf {
    cgroup_root.join(format!("user.slice/user-{uid}.slice"))
}

/// `pids.current` of the invoking user's systemd slice: the tasks — processes
/// and threads — charged to everything that user runs, this daemon and every
/// agent subtree under it. `None` when the slice has no readable file (not
/// Linux, cgroup v1, a container with its own cgroup namespace): an unreadable
/// count is absent, never `0`.
#[must_use]
pub fn user_slice_tasks() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata("/proc/self").ok()?.uid();
        read_pids_current(&user_slice_dir_in(Path::new("/sys/fs/cgroup"), uid))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// `pids.current` of the cgroup directory `dir`. `None` when the file is
/// missing, unreadable or malformed.
#[must_use]
pub fn read_pids_current(dir: &Path) -> Option<u64> {
    parse_pids_current(&std::fs::read_to_string(dir.join("pids.current")).ok()?)
}

/// A cgroup v2 `pids.current` body: one non-negative decimal count with the
/// kernel's trailing newline. `None` for anything else.
#[must_use]
pub fn parse_pids_current(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// The task-count counters of one cgroup, each read on its own: one that
/// cannot be read is `None`, never `0`, and does not take the others with it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupPids {
    /// `pids.current`: tasks (processes and threads) charged to the cgroup.
    pub current: Option<u64>,
    /// `pids.max`: the limit. `None` when unlimited (`max`) as well as when
    /// unreadable: neither is a number.
    pub max: Option<u64>,
    /// The `max` line of `pids.events`: how many times a fork or clone was
    /// refused because the cgroup (or an ancestor) was at its limit.
    pub events_max: Option<u64>,
}

/// The cgroup v2 path of a `/proc/<pid>/cgroup` body: the `0::<path>` entry,
/// without its leading `/`. `None` for a body with no v2 entry (cgroup v1), and
/// for a path that is not a plain descending path (a `..` component appears
/// when this process sits in a cgroup namespace whose root is not the mount's
/// root, so the path cannot be joined to the mount): absent, not a guess.
#[must_use]
pub fn parse_own_cgroup_path(proc_cgroup: &str) -> Option<PathBuf> {
    use std::path::Component;
    let path = proc_cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    let rel = Path::new(path.strip_prefix('/')?);
    rel.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then(|| rel.to_path_buf())
}

/// `pids.max` of the cgroup directory `dir`. `None` when the file is missing,
/// unreadable or reads `max` (no limit): there is no number to export.
#[must_use]
pub fn read_pids_max(dir: &Path) -> Option<u64> {
    parse_pids_current(&std::fs::read_to_string(dir.join("pids.max")).ok()?)
}

/// The `max` counter of a cgroup v2 `pids.events` body (`max <n>`, one line of
/// a flat keyed file). `None` when the line is missing or not one non-negative
/// integer.
#[must_use]
pub fn parse_pids_events_max(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("max "))?
        .trim()
        .parse()
        .ok()
}

/// All three [`CgroupPids`] counters of the cgroup directory `dir`.
#[must_use]
pub fn read_cgroup_pids(dir: &Path) -> CgroupPids {
    CgroupPids {
        current: read_pids_current(dir),
        max: read_pids_max(dir),
        events_max: std::fs::read_to_string(dir.join("pids.events"))
            .ok()
            .and_then(|t| parse_pids_events_max(&t)),
    }
}

/// The counters of the cgroup this daemon runs in — the unit cgroup that
/// refuses its threads, agent subtrees included — resolved from
/// `/proc/self/cgroup` under the cgroup v2 mount. All absent when the platform
/// has no cgroup v2, or the path cannot be resolved under the mount: never
/// `0`. The `0::` path is relative to the cgroup namespace's root, so a
/// process at that root sees `0::/`, which joins to the root of the mount.
/// Which cgroup that is depends on what is mounted there, not on the
/// namespace: a runtime that mounts the container's own cgroup at
/// `/sys/fs/cgroup` (`docker --cgroupns=private`) makes it that cgroup, with
/// every counter present (measured); a namespace entered without such a mount
/// (`unshare -C` alone) leaves the real root cgroup there, which has no
/// `pids.*` files, so all three are absent (measured).
#[must_use]
pub fn daemon_unit_pids() -> CgroupPids {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|body| parse_own_cgroup_path(&body))
            .map(|rel| read_cgroup_pids(&Path::new("/sys/fs/cgroup").join(rel)))
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        CgroupPids::default()
    }
}

/// `PROC_PIDTASKINFO` for the current PID: `pti_resident_size` is already in
/// bytes. Accepted only when the kernel filled the whole structure, which it
/// reports as the number of bytes written.
#[cfg(target_os = "macos")]
fn current_rss_bytes_macos() -> Option<u64> {
    let size = std::mem::size_of::<libc::proc_taskinfo>();
    let buffersize = libc::c_int::try_from(size).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    // SAFETY: `getpid()` names this live process, `PROC_PIDTASKINFO` is the
    // flavor that fills a `proc_taskinfo`, and `info` is a valid pointer to
    // `size` writable bytes — the `buffersize` passed alongside it. The kernel
    // writes no more than that and returns how much it did; `assume_init`
    // below runs only when it reported all `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            buffersize,
        )
    };
    if usize::try_from(written).ok() != Some(size) {
        return None;
    }
    // SAFETY: the kernel filled all `size` bytes of the structure.
    let resident = unsafe { info.assume_init() }.pti_resident_size;
    Some(resident)
}

/// Deadline for one `nvidia-smi` query: it blocks for long periods on a wedged
/// driver, and the host-status tick must not stall behind it.
#[cfg(target_os = "linux")]
const NVIDIA_SMI_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(target_os = "linux")]
fn read_gpu() -> Option<GpuReadings> {
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Set once `nvidia-smi` is found missing: later ticks neither spawn nor log.
    static NO_NVIDIA_SMI: AtomicBool = AtomicBool::new(false);
    if NO_NVIDIA_SMI.load(Ordering::Relaxed) {
        return None;
    }
    match query_nvidia_smi("nvidia-smi", NVIDIA_SMI_DEADLINE) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            NO_NVIDIA_SMI.store(true, Ordering::Relaxed);
            None
        }
        Err(e) => {
            log::debug!("nvidia-smi failed to start: {e}");
            None
        }
        Ok(readings) => readings,
    }
}

/// Run `program` as `nvidia-smi` with a `deadline`. `Err` is a spawn failure;
/// `Ok(None)` is a non-zero exit, a timeout (child killed and reaped) or
/// unparseable output.
#[cfg(target_os = "linux")]
fn query_nvidia_smi(
    program: &str,
    deadline: std::time::Duration,
) -> std::io::Result<Option<GpuReadings>> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(program);
    cmd.args([
        "--query-gpu=utilization.gpu,memory.used,memory.total",
        "--format=csv,noheader,nounits",
    ])
    .stdin(Stdio::null());
    match crate::proc_exec::run_bounded(cmd, deadline) {
        Ok(crate::proc_exec::Completion::Exited(out)) if out.status.success() => {
            Ok(parse_nvidia_smi(&String::from_utf8_lossy(&out.stdout)))
        }
        Ok(crate::proc_exec::Completion::Exited(out)) => {
            log::debug!("nvidia-smi exited with {}", out.status);
            Ok(None)
        }
        Ok(crate::proc_exec::Completion::TimedOut { .. }) => {
            log::debug!("nvidia-smi timed out after {deadline:?}; killing");
            Ok(None)
        }
        Err(crate::proc_exec::ExecError::Spawn(e)) => Err(e),
        Err(crate::proc_exec::ExecError::Collect(e)) => {
            log::debug!("nvidia-smi wait failed: {e}");
            Ok(None)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn read_gpu() -> Option<GpuReadings> {
    None
}

/// Aggregate `nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total
/// --format=csv,noheader,nounits` output: max utilisation, summed memory (MiB
/// in the source, bytes out). A row with a non-numeric cell (`[N/A]`) is
/// skipped; `None` when no row parses, so zero GPUs is absent, not zero.
#[must_use]
pub fn parse_nvidia_smi(text: &str) -> Option<GpuReadings> {
    const MIB: u64 = 1024 * 1024;
    let mut out = GpuReadings {
        utilisation: 0.0,
        mem_used_bytes: 0,
        mem_total_bytes: 0,
    };
    let mut any = false;
    for line in text.lines() {
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        let [util, used, total] = f.as_slice() else {
            continue;
        };
        let (Ok(util), Ok(used), Ok(total)) =
            (util.parse::<f64>(), used.parse::<u64>(), total.parse::<u64>())
        else {
            continue;
        };
        if !util.is_finite() {
            continue;
        }
        out.utilisation = out.utilisation.max((util / 100.0).clamp(0.0, 1.0));
        out.mem_used_bytes = out.mem_used_bytes.saturating_add(used.saturating_mul(MIB));
        out.mem_total_bytes = out
            .mem_total_bytes
            .saturating_add(total.saturating_mul(MIB));
        any = true;
    }
    any.then_some(out)
}

/// Sum `/proc/diskstats` over whole disks (`is_whole_disk` rejects partitions;
/// loop and ram devices are skipped by name). Sectors are 512 bytes. `None`
/// when no whole disk is listed.
#[must_use]
pub fn parse_diskstats(text: &str, is_whole_disk: impl Fn(&str) -> bool) -> Option<DiskCounters> {
    let mut out = DiskCounters {
        read_bytes: 0,
        write_bytes: 0,
        io_ms_max: 0,
    };
    let mut any = false;
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let Some(&name) = f.get(2) else { continue };
        if f.len() < 13
            || name.starts_with("loop")
            || name.starts_with("ram")
            || !is_whole_disk(name)
        {
            continue;
        }
        let (Ok(rd), Ok(wr), Ok(ms)) =
            (f[5].parse::<u64>(), f[9].parse::<u64>(), f[12].parse::<u64>())
        else {
            continue;
        };
        out.read_bytes = out.read_bytes.saturating_add(rd.saturating_mul(512));
        out.write_bytes = out.write_bytes.saturating_add(wr.saturating_mul(512));
        out.io_ms_max = out.io_ms_max.max(ms);
        any = true;
    }
    any.then_some(out)
}

/// Sum `/proc/net/dev` over non-loopback interfaces. `None` when none is
/// listed or none parses.
#[must_use]
pub fn parse_net_dev(text: &str) -> Option<NetCounters> {
    let mut out = NetCounters {
        rx_bytes: 0,
        tx_bytes: 0,
    };
    let mut any = false;
    for line in text.lines() {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let f: Vec<&str> = rest.split_whitespace().collect();
        let (Some(rx), Some(tx)) = (
            f.first().and_then(|v| v.parse::<u64>().ok()),
            f.get(8).and_then(|v| v.parse::<u64>().ok()),
        ) else {
            continue;
        };
        out.rx_bytes = out.rx_bytes.saturating_add(rx);
        out.tx_bytes = out.tx_bytes.saturating_add(tx);
        any = true;
    }
    any.then_some(out)
}

#[cfg(test)]
#[path = "host_status_tests.rs"]
mod tests;
