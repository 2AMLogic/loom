//! Pre-dispatch disk admission floor (#18036).
//!
//! While any volume the daemon writes to is below a low hard floor, no new
//! step and no new role tick starts. Running work is never stopped. This is a
//! pause, not a cap: it does not reduce `maxConcurrent` (#12406), it holds
//! everything until space returns. The operator ruled it in on #18036 as the
//! one exception to #12406's removal of the disk admission terms.
//!
//! # What is probed
//!
//! The worktree root of every registered repo, `/`, `/tmp`, and Docker's data
//! root (`docker info`'s `DockerRootDir`) when this host has session-managed
//! seats or any registered repo launches in ephemeral containers. Paths on one filesystem are judged once. A volume
//! that cannot be measured never holds (unknown is not zero, #4164), and a
//! read-only filesystem is skipped: nothing can fill it.
//!
//! # Floor and hysteresis
//!
//! `autonomous.diskAdmissionFloorGb` (env `LOOM_DISK_ADMISSION_FLOOR_GB`),
//! default 10 GiB, `0` disables. The latch is one per daemon, so the floor (and
//! the set of volumes) is read from one configuration root: the daemon's own
//! workspace, never the repo being reclaimed. A volume goes low below the floor and
//! recovers only above the floor plus a fifth of it, at most 2 GiB. A volume
//! too small ever to exceed that recovery threshold is judged against at most
//! a quarter of its own size instead, so a small tmpfs `/tmp` cannot hold the
//! host while empty.
//!
//! # Reclaim
//!
//! Entering the hold records a reclaim request, which the work finder's next
//! [`crate::eager_reclaim::tick`] takes (in the same tick when that tick is
//! what noticed). See [`crate::eager_reclaim`] for what the request bypasses.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::disk_headroom::Capacity;

/// Env override for the floor, in GiB. `0` disables.
pub const FLOOR_ENV: &str = "LOOM_DISK_ADMISSION_FLOOR_GB";

/// Config path of the floor, in GiB. `0` disables.
pub const FLOOR_CONFIG_PATH: &str = "autonomous.diskAdmissionFloorGb";

/// Default floor, in GiB.
pub const DEFAULT_FLOOR_GB: u64 = 10;

const GIB: u64 = 1024 * 1024 * 1024;

/// Paths named per low volume. A host can have hundreds of worktree roots on
/// one filesystem.
const MAX_NAMED_PATHS: usize = 4;

/// The most free space above the floor a low volume needs before it recovers.
const MAX_HYSTERESIS_BYTES: u64 = 2 * GIB;

/// One probed path and its reading.
#[derive(Debug, Clone)]
pub struct Sample {
    /// What the path is, for the log lines.
    pub label: &'static str,
    pub path: PathBuf,
    pub(crate) capacity: Capacity,
}

/// A filesystem identity: the device, or the path when the device is unknown.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum VolumeKey {
    Device(u64),
    Path(PathBuf),
}

/// One volume that is holding dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowVolume {
    /// The probed paths on it, e.g. `/ (/), /tmp (/tmp)`; past
    /// [`MAX_NAMED_PATHS`] the rest are counted.
    pub paths: String,
    pub free_bytes: u64,
    /// The floor this volume is judged against.
    pub floor_bytes: u64,
}

/// The floor and the free space a low volume must exceed to recover.
fn thresholds(floor_bytes: u64, usable_bytes: Option<u64>) -> (u64, u64) {
    let resume = |floor: u64| floor.saturating_add(MAX_HYSTERESIS_BYTES.min(floor / 5));
    let floor = match usable_bytes {
        // It could never recover from the configured floor.
        Some(usable) if usable <= resume(floor_bytes) => floor_bytes.min(usable / 4),
        _ => floor_bytes,
    };
    (floor, resume(floor))
}

fn name_paths(paths: &[String]) -> String {
    let named = paths[..paths.len().min(MAX_NAMED_PATHS)].join(", ");
    match paths.len().saturating_sub(MAX_NAMED_PATHS) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

/// Which volumes are low, carried between evaluations for the hysteresis.
#[derive(Debug, Default)]
pub struct Latch {
    low: BTreeSet<VolumeKey>,
}

impl Latch {
    /// Judge `samples` against `floor_gb` and return the volumes that hold
    /// dispatch. Empty means not held.
    pub fn update(&mut self, samples: &[Sample], floor_gb: u64) -> Vec<LowVolume> {
        let mut volumes: BTreeMap<VolumeKey, (Vec<String>, u64, Option<u64>)> = BTreeMap::new();
        let floor_bytes = floor_gb.saturating_mul(GIB);
        for sample in samples.iter().filter(|_| floor_gb > 0) {
            let capacity = sample.capacity;
            // An unmeasurable volume never holds; a read-only one cannot fill.
            let Some(free) = capacity.free_bytes.filter(|_| !capacity.read_only) else {
                continue;
            };
            let key = capacity
                .device
                .map_or_else(|| VolumeKey::Path(sample.path.clone()), VolumeKey::Device);
            let name = format!("{} ({})", sample.label, sample.path.display());
            let entry = volumes
                .entry(key)
                .or_insert_with(|| (Vec::new(), free, capacity.usable_bytes));
            if !entry.0.contains(&name) {
                entry.0.push(name);
            }
        }
        let mut low = Vec::new();
        let mut keys = BTreeSet::new();
        for (key, (paths, free, usable)) in volumes {
            let (floor, resume_above) = thresholds(floor_bytes, usable);
            let is_low = if self.low.contains(&key) {
                free <= resume_above
            } else {
                free < floor
            };
            if is_low {
                keys.insert(key);
                low.push(LowVolume {
                    paths: name_paths(&paths),
                    free_bytes: free,
                    floor_bytes: floor,
                });
            }
        }
        self.low = keys;
        low
    }

    #[must_use]
    pub fn held(&self) -> bool {
        !self.low.is_empty()
    }
}

/// The latch plus the pending reclaim request.
#[derive(Debug, Default)]
struct State {
    latch: Latch,
    reclaim_requested: bool,
    /// The daemon's configuration root: see [`State::config_root`].
    root: Option<PathBuf>,
    /// Tickets handed to readings, and the newest one published.
    issued: u64,
    published: u64,
}

impl State {
    /// The one root every evaluation reads the floor from. The first caller
    /// pins it: the dispatch and role loops, which both pass the daemon's
    /// workspace.
    fn config_root(&mut self, requested: &Path) -> PathBuf {
        self.root
            .get_or_insert_with(|| requested.to_path_buf())
            .clone()
    }

    /// A ticket taken before a reading starts.
    fn begin(&mut self) -> u64 {
        self.issued += 1;
        self.issued
    }

    /// Apply a reading unless one started after it has already been applied:
    /// callers measure concurrently, and an older healthy reading must not
    /// clear a newer hold.
    fn publish(&mut self, ticket: u64, samples: &[Sample], floor_gb: u64) -> bool {
        if ticket < self.published {
            return self.latch.held();
        }
        self.published = ticket;
        self.apply(samples, floor_gb)
    }

    fn apply(&mut self, samples: &[Sample], floor_gb: u64) -> bool {
        let was_held = self.latch.held();
        let low = self.latch.update(samples, floor_gb);
        let held = self.latch.held();
        if held && !was_held {
            self.reclaim_requested = true;
            log::warn!(
                "disk_floor: holding new dispatch — below the admission floor: {}. Running work \
                 continues; a reclaim pass is requested (#18036)",
                describe(&low)
            );
        } else if was_held && !held {
            self.reclaim_requested = false;
            log::info!("disk_floor: dispatch hold lifted — every volume is above the floor");
        }
        held
    }
}

fn describe(low: &[LowVolume]) -> String {
    let gib = |bytes: u64| {
        #[allow(clippy::cast_precision_loss)]
        let value = bytes as f64 / GIB as f64;
        format!("{value:.1}G")
    };
    low.iter()
        .map(|v| format!("{}: {} free, floor {}", v.paths, gib(v.free_bytes), gib(v.floor_bytes)))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(not(test))]
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    static STATE: std::sync::OnceLock<std::sync::Mutex<State>> = std::sync::OnceLock::new();
    let mut state = STATE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut state)
}

/// Unit-test builds keep the latch per thread, so one test's hold never leaks
/// into another running beside it.
#[cfg(test)]
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    test_override::STATE.with(|state| f(&mut state.borrow_mut()))
}

/// Resolve the floor in GiB — precedence **env > config > default**. `0`
/// disables; an unparseable value falls through.
#[must_use]
pub fn resolve_floor_gb(root: &Path) -> u64 {
    let effective = crate::config_resolver::resolve_effective_config(root);
    floor_from(
        std::env::var(FLOOR_ENV).ok().as_deref(),
        crate::config_resolver::get_path(&effective, FLOOR_CONFIG_PATH)
            .and_then(serde_json::Value::as_u64),
    )
}

fn floor_from(env: Option<&str>, config: Option<u64>) -> u64 {
    env.and_then(|raw| raw.trim().parse().ok())
        .or(config)
        .unwrap_or(DEFAULT_FLOOR_GB)
}

/// The floor and, unless it is disabled, a reading of every volume. Blocking
/// (`statvfs` and config reads, one per registered repo); Docker's data root
/// comes from the cache [`refresh_docker_root`] fills.
fn measure(fallback_root: &Path) -> (u64, Vec<Sample>) {
    let floor_gb = resolve_floor_gb(fallback_root);
    let samples = if floor_gb == 0 {
        Vec::new()
    } else {
        gather(fallback_root)
    };
    (floor_gb, samples)
}

/// Probe every volume and return whether new dispatch is held. Blocking.
pub fn evaluate(fallback_root: &Path) -> bool {
    let (root, ticket) = with_state(|state| (state.config_root(fallback_root), state.begin()));
    let (floor_gb, samples) = measure(&root);
    with_state(|state| state.publish(ticket, &samples, floor_gb))
}

/// The async callers' [`evaluate`]: refreshes Docker's data root and takes the
/// readings on the blocking pool. Readings that could not be taken leave the
/// last verdict standing.
pub async fn check(fallback_root: &Path) -> bool {
    let root = with_state(|state| state.config_root(fallback_root));
    refresh_docker_root(&root).await;
    let ticket = with_state(State::begin);
    #[cfg(not(test))]
    let measured = tokio::task::spawn_blocking(move || measure(&root))
        .await
        .ok();
    // The test seams are per thread.
    #[cfg(test)]
    let measured = Some(measure(&root));
    match measured {
        Some((floor_gb, samples)) => with_state(|state| state.publish(ticket, &samples, floor_gb)),
        None => is_held(),
    }
}

/// Whether the last evaluation held dispatch.
#[must_use]
pub fn is_held() -> bool {
    with_state(|state| state.latch.held())
}

/// Whether an engaged hold is still warranted right now: the reclaim pass's
/// between-tier check. Never engages a hold that is not already in force. It
/// takes no root: the pass may be reclaiming a repo whose config sets another
/// floor.
pub fn still_held() -> bool {
    let root = with_state(|state| state.root.clone().filter(|_| state.latch.held()));
    root.is_some_and(|root| evaluate(&root))
}

/// Take the pending reclaim request, if any.
#[must_use]
pub fn take_reclaim_request() -> bool {
    with_state(|state| std::mem::take(&mut state.reclaim_requested))
}

/// Put a taken request back: its pass could not run yet.
pub fn request_reclaim() {
    with_state(|state| state.reclaim_requested = state.latch.held());
}

/// Where a new worktree of `root` would be created: the configured root, or
/// the default when the shell helper would fall back from an unusable one.
fn worktree_probe_path(root: &Path) -> PathBuf {
    crate::worktree_root::worktree_root_readable(root)
}

#[cfg(not(test))]
fn gather(fallback_root: &Path) -> Vec<Sample> {
    let roots = crate::workspace_registry::WorkspaceRegistry::load_effective_roots(fallback_root);
    // The fixed mounts first: they are the ones a log line names.
    let mut paths: Vec<(&'static str, PathBuf)> =
        vec![("/", PathBuf::from("/")), ("/tmp", PathBuf::from("/tmp"))];
    // Not walked up to an ancestor: a data root this host cannot see (a Docker
    // VM, a remote engine) is unavailable, not the volume above it.
    if let Some(docker) = docker_data_root().filter(|path| path.exists()) {
        paths.push(("Docker data root", docker));
    }
    paths.extend(
        roots
            .iter()
            .filter(|root| root.is_dir())
            .map(|root| ("worktree root", worktree_probe_path(root))),
    );
    paths
        .into_iter()
        .map(|(label, path)| {
            let capacity = crate::disk_headroom::probe_capacity(&path);
            Sample {
                label,
                path,
                capacity,
            }
        })
        .collect()
}

/// Unit-test builds never consult the host's real disks: a CI runner below the
/// floor must not flip unrelated dispatch tests to held.
#[cfg(test)]
fn gather(_fallback_root: &Path) -> Vec<Sample> {
    test_override::SAMPLES.with(|samples| samples.borrow().clone())
}

// ============================================================================
// Docker's data root
// ============================================================================

/// How long a `DockerRootDir` answer is reused.
#[cfg(not(test))]
const DOCKER_ROOT_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// The discovered data root. Lookups run concurrently and can outlive a Docker
/// context change, so only a reply newer than the published one is applied.
#[derive(Debug)]
struct DockerRootCache {
    checked_at: Option<std::time::Instant>,
    root: Option<PathBuf>,
    issued: u64,
    published: u64,
}

impl DockerRootCache {
    const fn new() -> Self {
        Self {
            checked_at: None,
            root: None,
            issued: 0,
            published: 0,
        }
    }

    /// A ticket taken before a lookup starts.
    fn begin(&mut self) -> u64 {
        self.issued += 1;
        self.issued
    }

    /// `answer` is `None` when Docker could not be asked, which keeps the
    /// previous path; `Some(None)` clears it.
    fn publish(&mut self, ticket: u64, answer: Option<Option<PathBuf>>) {
        if ticket < self.published {
            return;
        }
        self.published = ticket;
        self.checked_at = Some(std::time::Instant::now());
        if let Some(root) = answer {
            self.root = root;
        }
    }
}

static DOCKER_ROOT: std::sync::Mutex<DockerRootCache> =
    std::sync::Mutex::new(DockerRootCache::new());

/// The cached `DockerRootDir`, when containerized seats are configured.
#[must_use]
pub fn docker_data_root() -> Option<PathBuf> {
    DOCKER_ROOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .root
        .clone()
}

/// An engine on this host: the endpoint that reaches it and where it stores
/// images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEngine {
    pub endpoint: String,
    pub data_root: PathBuf,
    pub free_gb: Option<u64>,
}

/// The engine the Docker CLI targets now, when it is on this host. Never
/// cached: a pass that deletes must measure, list and remove on one engine, so
/// it pins every command to the returned endpoint. Blocking.
#[must_use]
pub fn local_engine() -> Option<LocalEngine> {
    query_local_engine().flatten()
}

/// Whether a Docker endpoint can be an engine on this host's own filesystems.
/// Only the stock system and rootless sockets qualify: a remote engine or a
/// Docker Desktop VM can report a path that also exists here. A socket can
/// still be forwarded onto one of these paths, so [`query_local_engine`] also
/// requires the engine to report this host's name.
fn endpoint_is_local(endpoint: &str) -> bool {
    endpoint.strip_prefix("unix://").is_some_and(|socket| {
        matches!(socket, "/var/run/docker.sock" | "/run/docker.sock")
            || socket
                .strip_prefix("/run/user/")
                .and_then(|rest| rest.strip_suffix("/docker.sock"))
                .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Refresh the cached `DockerRootDir` when it is stale. A failed `docker info`
/// keeps the previous path (its free space is still read live). A disabled
/// floor asks Docker nothing.
async fn refresh_docker_root(fallback_root: &Path) {
    #[cfg(test)]
    let _ = fallback_root;
    #[cfg(not(test))]
    {
        let fresh = DOCKER_ROOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .checked_at
            .is_some_and(|at| at.elapsed() < DOCKER_ROOT_TTL);
        if fresh || resolve_floor_gb(fallback_root) == 0 {
            return;
        }
        let ticket = DOCKER_ROOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .begin();
        let root = fallback_root.to_path_buf();
        let probed =
            tokio::task::spawn_blocking(move || docker_in_use(&root).then(query_local_engine))
                .await;
        let answer = match probed {
            Ok(None) => Some(None),
            // Asked and answered: an engine elsewhere clears the old path.
            Ok(Some(Some(engine))) => Some(engine.map(|engine| engine.data_root)),
            Ok(Some(None)) | Err(_) => None,
        };
        DOCKER_ROOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .publish(ticket, answer);
    }
}

/// Whether launches from a workspace with this config run in a new container:
/// Claude's `runtimes.containment.enabled` (as `spawn-claude.sh` reads it) or
/// the native harnesses' own switch.
fn launches_in_containers(claude_env: Option<&str>, config: &serde_json::Value) -> bool {
    let claude = match claude_env.filter(|value| !value.is_empty()) {
        Some(value) => Some(value.to_string()),
        None => {
            crate::config_resolver::get_path(config, "runtimes.containment.enabled").map(|value| {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_string)
            })
        }
    };
    matches!(claude.as_deref(), Some("1" | "true" | "yes"))
        || crate::worker_spawn::containment::enabled(config)
}

/// Whether this host puts work on a Docker engine: ephemeral containment in
/// any registered root, or a session-managed seat.
#[cfg(not(test))]
fn docker_in_use(fallback_root: &Path) -> bool {
    let claude_env = std::env::var("LOOM_SWEEP_CONTAINERIZED").ok();
    crate::workspace_registry::WorkspaceRegistry::load_effective_roots(fallback_root)
        .iter()
        .any(|root| {
            let config = crate::config_resolver::resolve_effective_config(root);
            launches_in_containers(claude_env.as_deref(), &config)
        })
        || docker_seats_enabled(fallback_root)
}

/// Whether this host runs containerized seats: a session-managed Codex account
/// in any registered root, or an adopted Claude or OpenCode seat.
#[cfg(not(test))]
fn docker_seats_enabled(fallback_root: &Path) -> bool {
    use crate::tokens_pool::{claude_seat, opencode_seat, session_lifecycle, session_seats};

    let has_adopted = |seat_root: PathBuf| {
        std::fs::read_dir(seat_root).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| session_lifecycle::is_session_managed(&entry.path()))
        })
    };
    [claude_seat::seat_root(), opencode_seat::seat_root()]
        .into_iter()
        .flatten()
        .any(has_adopted)
        || !session_seats::seats(fallback_root).is_empty()
}

fn docker_stdout(args: &[&str]) -> Option<String> {
    let mut command = std::process::Command::new(crate::docker_bin::resolve().ok()?);
    command.args(args);
    let timeout = std::time::Duration::from_secs(10);
    match crate::proc_exec::run_bounded(command, timeout) {
        Ok(crate::proc_exec::Completion::Exited(output)) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        _ => None,
    }
}

/// A socket path and a hostname can match even across mount namespaces, so
/// where `/proc` allows it, identify the listener and compare the directory as
/// resolved through its process root with the one we would probe.
///
/// A `PermissionDenied` error from this or [`verified_storage`] means "cannot
/// look", the normal case for a daemon that is not root beside a root dockerd:
/// the caller then measures by path. Any other error is evidence against the
/// path (a proxy, another mount namespace), and nothing is measured.
#[cfg(target_os = "linux")]
fn engine_process(endpoint: &str) -> io::Result<PathBuf> {
    use std::os::unix::net::UnixStream;

    let socket = endpoint
        .strip_prefix("unix://")
        .ok_or(io::ErrorKind::InvalidInput)?;
    let socket = UnixStream::connect(socket)?;
    let peer = rustix::net::sockopt::socket_peercred(&socket)?;
    let pid = peer.pid.as_raw_pid();
    // Socket activation: the listener is the service manager, which says
    // nothing about the engine behind it.
    if pid == 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    dockerd_process(PathBuf::from(format!("/proc/{pid}")))
}

/// `process` (a `/proc/<pid>` directory) when it runs dockerd.
#[cfg(target_os = "linux")]
fn dockerd_process(process: PathBuf) -> io::Result<PathBuf> {
    let executable = std::fs::read_link(process.join("exe"))?;
    if executable.file_name().is_some_and(|name| name == "dockerd") {
        Ok(process)
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

#[cfg(not(target_os = "linux"))]
fn engine_process(_: &str) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
fn verified_storage(process: &Path, data_root: &Path) -> io::Result<std::fs::File> {
    use rustix::fs::{open, openat2, Mode, OFlags, ResolveFlags};
    use std::os::unix::fs::MetadataExt;

    // Resolve absolute symlinks under dockerd's root as well. Following them
    // from /proc/<pid>/root with ordinary stat could escape to Loom's root.
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let root = open(process.join("root"), flags, Mode::empty())?;
    let engine = openat2(root, data_root, flags, Mode::empty(), ResolveFlags::IN_ROOT)?;
    let directory = std::fs::File::from(engine);
    let storage = directory.metadata()?;
    let local = data_root.metadata()?;
    if local.dev() == storage.dev() && local.ino() == storage.ino() {
        Ok(directory)
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

#[cfg(not(target_os = "linux"))]
fn verified_storage(_: &Path, _: &Path) -> io::Result<std::fs::File> {
    Err(io::ErrorKind::Unsupported.into())
}

/// `None` when Docker could not be asked; `Some(None)` when the engine stores
/// its images somewhere this host cannot measure.
fn query_local_engine() -> Option<Option<LocalEngine>> {
    query_engine_with(engine_process)
}

fn query_engine_with(
    peer: impl FnOnce(&str) -> io::Result<PathBuf>,
) -> Option<Option<LocalEngine>> {
    // Unit-test builds never ask the host's Docker, only a test double.
    #[cfg(test)]
    std::env::var_os(crate::docker_bin::DOCKER_BIN_ENV)?;
    // `DOCKER_CONTEXT` overrides `DOCKER_HOST`, as in the Docker CLI.
    let host = std::env::var("DOCKER_HOST")
        .ok()
        .filter(|host| !host.is_empty() && std::env::var_os("DOCKER_CONTEXT").is_none());
    let endpoint = host.or_else(|| {
        docker_stdout(&[
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ])
    })?;
    if !endpoint_is_local(&endpoint) {
        return Some(None);
    }
    let info = docker_stdout(&[
        "--host",
        &endpoint,
        "info",
        "--format",
        "{{.Name}}\n{{.DockerRootDir}}",
    ])?;
    let (name, data_root) = info.split_once('\n')?;
    if name.trim() != crate::watchdog::escalate::hostname() {
        return Some(None);
    }
    let data_root = PathBuf::from(data_root.trim());
    if !data_root.is_absolute() {
        return Some(None);
    }
    let directory = match peer(&endpoint).and_then(|process| verified_storage(&process, &data_root))
    {
        Ok(directory) => Some(directory),
        // Unverifiable, not disproven: the local-socket and hostname checks
        // stand, so measure the path itself (never an ancestor of it).
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => None,
        Err(_) => return Some(None),
    };
    if directory.is_none() && !data_root.is_dir() {
        return Some(None);
    }
    Some(Some(LocalEngine {
        endpoint,
        free_gb: crate::disk_headroom::free_gb(&data_root, directory.as_ref()),
        data_root,
    }))
}

/// Test-only: pin the volumes [`evaluate`] sees on the current thread.
#[cfg(test)]
pub(crate) mod test_override {
    use super::{Capacity, Sample, State, GIB};
    use std::cell::RefCell;
    use std::path::PathBuf;

    thread_local! {
        pub(super) static STATE: RefCell<State> = RefCell::default();
        pub(super) static SAMPLES: RefCell<Vec<Sample>> = const { RefCell::new(Vec::new()) };
    }

    /// A writable volume `device` with `free_gb` of `total_gb` free.
    pub(crate) fn volume(label: &'static str, device: u64, free_gb: u64, total_gb: u64) -> Sample {
        Sample {
            label,
            path: PathBuf::from(label),
            capacity: Capacity {
                free_bytes: Some(free_gb * GIB),
                total_bytes: Some(total_gb * GIB),
                usable_bytes: Some(total_gb * GIB),
                device: Some(device),
                read_only: false,
            },
        }
    }

    /// Pin the probed volumes until the returned guard drops, which also
    /// clears this thread's latch.
    pub(crate) fn pin(samples: Vec<Sample>) -> Pinned {
        SAMPLES.with(|s| *s.borrow_mut() = samples);
        Pinned
    }

    pub(crate) struct Pinned;

    impl Drop for Pinned {
        fn drop(&mut self) {
            SAMPLES.with(|s| s.borrow_mut().clear());
            STATE.with(|s| *s.borrow_mut() = State::default());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "disk_floor_tests.rs"]
mod tests;
