//! Observed per-repo agent-scope memory peaks (#11094, slice 1).
//!
//! # Why this exists
//!
//! Each agent scope's `memory.peak` (cgroup v2) is recorded per repo, so
//! `loom-daemon ram-scope-limit`'s `auto` mode (#12246) can size an agent's
//! `MemoryMax` from the repo's history, and so every ended scope is exported
//! as `scope.memory` telemetry (#12241). A transient scope's cgroup vanishes
//! when its last process exits, so the peak cannot be read *after* the sweep
//! ends; [`observe`] samples every live scope each work-finder tick
//! (`memory.peak` is itself a monotonic high-water mark, so a sample never
//! loses the peak), and when a scope disappears from the live set its last
//! sample is folded into the repo's rolling history and emitted as telemetry.
//!
//! This history no longer feeds dispatch admission: #11094 charged admission
//! with it and reserved every in-flight sweep's unrealised peak, and #12330
//! removed that RAM term (operator ruling).
//!
//! A missing cgroup file (macOS, cgroup v1, a scope that never got created) is
//! a no-op, never an error.
//!
//! # Every agent scope, not only sweeps
//!
//! The live set is the issue and PR claim scopes **plus** every
//! `loom-agent-*.scope` found under [`AGENTS_SLICE`] ([`discover_scopes`]), so
//! a role agent (Doctor, Judge, …) that holds no issue lock is still sampled.
//! Such a scope is attributed to the workspace its processes run in (their
//! `/proc/<pid>/cwd`), else to [`UNATTRIBUTED_REPO`].
//!
//! # The applied limit, and clipped peaks (#12241)
//!
//! Each sample also reads the scope's `memory.max` (the `MemoryMax` that
//! `loom-daemon ram-scope-limit` put on it, or none) and the `max` /
//! `oom_kill` counters of `memory.events`. When the scope ends they are
//! exported with its peak (`scope.memory` record, `loom.agent_scope.oom_kills`
//! counter). A scope with a limit whose peak reached it, or that hit it at
//! all (`memory.events` `max` or `oom_kill`), is **clipped**: `memory.peak`
//! cannot exceed `memory.max`, so its peak is the cap, not the build's real
//! need. The flag is a signal only: a clipped peak is still folded into the
//! history (a lower bound that lets the derived cap grow), and how history
//! should treat it is #11094's to decide. The one exception is the fixed
//! backstop (#16271): a scope that ran into it was killed at the ceiling, so
//! its peak is not folded in ([`observe_samples`] takes the host's backstop).
//! The backstop never reads history, and a peak clipped by it would only
//! mis-size `auto`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Override for the store location (tests, odd hosts).
pub const PEAKS_PATH_ENV: &str = "LOOM_RAM_PEAKS_PATH";

/// Samples kept per repo. The high-water mark is the max of these, so one outlier ages
/// out after this many later sweeps instead of pinning the repo forever.
pub const HISTORY_LEN: usize = 8;

const GIB: u64 = 1024 * 1024 * 1024;

/// History key for a live agent scope that maps to no managed workspace.
pub const UNATTRIBUTED_REPO: &str = "(unattributed)";

/// Unit-name prefix shared by Claude and native worker scopes (#6129, #16272).
pub const AGENT_SCOPE_PREFIX: &str = "loom-agent-";

/// Prefix of `spawn-claude.sh`'s throwaway probe scopes, which are not agents.
const PROBE_SCOPE_PREFIX: &str = "loom-agent-probe-";

/// On-disk format this build writes. A file with no `version` field is the
/// original format (read as current); a higher one is never overwritten.
pub const STORE_VERSION: u32 = 1;

/// One live scope's attribution and, once measured, its last sample.
///
/// Every field added after the first release is additive and
/// `#[serde(default)]`, so an older daemon (which ignores unknown fields) can
/// still read a store written by this build (#11182).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlight {
    pub repo: String,
    /// The claimed issue; `None` for a role agent with no issue lock.
    #[serde(default)]
    pub issue: Option<u32>,
    pub peak_bytes: u64,
    pub current_bytes: u64,
    /// Whether a cgroup read succeeded, even if the peak was zero. Older
    /// stores only wrote entries for scopes they had already measured.
    #[serde(default = "legacy_entry_was_sampled")]
    sampled: bool,
    /// The issue step's or role agent's role, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The scope's `memory.max` at its last sample; `None` = no limit (#12241).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<u64>,
    /// `memory.events` `max`: times usage hit the limit (#12241).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub events_max: u64,
    /// `memory.events` `oom_kill`: processes OOM-killed inside the scope.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub oom_kills: u64,
}

impl InFlight {
    /// Whether this scope's peak is clipped at its limit ([`is_clipped`]).
    #[must_use]
    pub fn clipped(&self) -> bool {
        is_clipped(
            self.peak_bytes,
            self.limit_bytes,
            MemoryEvents {
                max: self.events_max,
                oom_kill: self.oom_kills,
            },
        )
    }
}

fn legacy_entry_was_sampled() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// The `memory.events` counters that say a scope ran into its limit (#12241).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryEvents {
    /// Times the scope's usage hit `memory.max`.
    pub max: u64,
    /// Processes the kernel OOM-killed inside the scope.
    pub oom_kill: u64,
}

/// Parse a cgroup v2 `memory.events` file (`<key> <count>` lines). Unknown
/// keys and garbage lines are ignored; a missing key counts as `0`.
#[must_use]
pub fn parse_memory_events(contents: &str) -> MemoryEvents {
    let mut out = MemoryEvents::default();
    for line in contents.lines() {
        let mut it = line.split_whitespace();
        let (Some(key), Some(value), None) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let Ok(n) = value.parse::<u64>() else {
            continue;
        };
        match key {
            "max" => out.max = n,
            "oom_kill" => out.oom_kill = n,
            _ => {}
        }
    }
    out
}

/// A scope's peak is **clipped** when a limit applied and the peak reached it,
/// or the scope hit it at all (`max` or `oom_kill` events): the kernel kept
/// usage at or under `memory.max`, so `memory.peak` is the cap, not the real
/// need. Without a limit it is never clipped: cgroup v2 `oom_kill` also counts
/// kills by the global OOM killer, and such a scope's peak is genuine.
#[must_use]
pub fn is_clipped(peak_bytes: u64, limit_bytes: Option<u64>, events: MemoryEvents) -> bool {
    limit_bytes.is_some_and(|l| peak_bytes >= l || events.max > 0 || events.oom_kill > 0)
}

/// One read of a scope's cgroup memory files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScopeSample {
    pub peak: u64,
    pub current: u64,
    /// `memory.max`; `None` when it is `max` (no limit) or unreadable.
    pub limit: Option<u64>,
    pub events: MemoryEvents,
}

impl From<(u64, u64)> for ScopeSample {
    fn from((peak, current): (u64, u64)) -> Self {
        Self {
            peak,
            current,
            ..Self::default()
        }
    }
}

/// Where a scope's applied `MemoryMax` came from (#12241), as
/// `ram-scope-limit` decides it: an explicit value (`env`, `config`), derived
/// from the repo's peak history (`history`), the derived value's floor
/// (`floor`), the fixed host backstop (`backstop`, #16271), or no limit
/// (`none`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LimitSource {
    Env,
    /// An explicit limit from the `autonomous.agentMemoryMax` config key.
    Config,
    History,
    Floor,
    /// The fixed backstop, a share of host RAM (#16271).
    Backstop,
    None,
}

impl LimitSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Config => "config",
            Self::History => "history",
            Self::Floor => "floor",
            Self::Backstop => "backstop",
            Self::None => "none",
        }
    }
}

/// `ram-scope-limit`'s default floor for a derived limit, MiB.
pub const SCOPE_LIMIT_DEFAULT_FLOOR_MB: u64 = 4096;

const MIB: u64 = 1024 * 1024;

/// Classify an applied scope limit: no limit is `none`; a limit equal to the
/// explicit MiB value (`explicit`, with the [`LimitSource`] it came from:
/// `env` for `LOOM_SWEEP_MEMORY_MAX`, `config` for `autonomous.agentMemoryMax`)
/// is that source; one equal to the host's fixed backstop (`backstop_mb`,
/// #16271) is `backstop`; one equal to the floor is `floor`; any other is
/// `history` (derived from the repo's peak).
#[must_use]
pub fn classify_limit(
    limit_bytes: Option<u64>,
    explicit: Option<(u64, LimitSource)>,
    backstop_mb: Option<u64>,
    floor_mb: u64,
) -> LimitSource {
    let Some(limit) = limit_bytes else {
        return LimitSource::None;
    };
    let mb = limit / MIB;
    if limit % MIB == 0 {
        if let Some((explicit_mb, source)) = explicit {
            if explicit_mb == mb {
                return source;
            }
        }
        if backstop_mb.is_some_and(|b| b == mb) {
            return LimitSource::Backstop;
        }
        if mb == floor_mb {
            return LimitSource::Floor;
        }
    }
    LimitSource::History
}

/// [`classify_limit`] against the settings `ram-scope-limit` resolved for
/// `workspace` (env, then the config tiers; see
/// [`crate::ram_scope_limit::resolve`]) and this host's backstop -- the
/// daemon's env is the env `spawn-claude.sh` and `ram-scope-limit` inherit.
/// Without a workspace the daemon's own
/// ([`crate::ram_scope_limit::DAEMON_WORKSPACE_ENV`]) is used.
#[must_use]
pub fn classify_limit_resolved(limit_bytes: Option<u64>, workspace: Option<&Path>) -> LimitSource {
    let resolved = match workspace {
        Some(w) => crate::ram_scope_limit::resolve_process(w),
        None => {
            let daemon = std::env::var_os(crate::ram_scope_limit::DAEMON_WORKSPACE_ENV)
                .map_or_else(|| PathBuf::from("."), PathBuf::from);
            crate::ram_scope_limit::resolve_process(&daemon)
        }
    };
    classify_resolved(limit_bytes, &resolved, host_backstop_mb())
}

fn classify_resolved(
    limit_bytes: Option<u64>,
    resolved: &crate::ram_scope_limit::Resolved,
    backstop_mb: Option<u64>,
) -> LimitSource {
    use crate::ram_scope_limit::{MaxMode, Source};
    let explicit = match (&resolved.max.value, &resolved.max.source) {
        (MaxMode::Mib(mb), Source::Env(_)) => Some((*mb, LimitSource::Env)),
        (MaxMode::Mib(mb), Source::Config(..)) => Some((*mb, LimitSource::Config)),
        _ => None,
    };
    classify_limit(limit_bytes, explicit, backstop_mb, resolved.floor_mb.value)
}

/// This host's fixed backstop in MiB (#16271):
/// [`crate::ram_scope_limit::backstop_mb`] of host RAM, `None` when host RAM
/// is unknown.
#[must_use]
pub fn host_backstop_mb() -> Option<u64> {
    crate::ram_scope_limit::backstop_mb(crate::ram_scope_limit::host_total_mb())
}

/// The role from the issue step's claim lock or the live role run
/// ([`attach_roles`]), else `sweep` for an issue-lock scope, else `unknown`.
/// Never parsed from the unit name, so a label value is always a known role.
#[must_use]
pub fn scope_role(role: Option<&str>, issue: Option<u32>) -> String {
    match role.filter(|r| !r.is_empty()) {
        Some(r) => r.to_string(),
        None if issue.is_some() => "sweep".to_string(),
        None => "unknown".to_string(),
    }
}

/// On-disk state: rolling peak history per repo plus the live scopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    /// Format version; absent in files written before versioning (read as 0).
    #[serde(default)]
    pub version: u32,
    /// Repo -> recent per-sweep peaks (bytes), oldest first.
    #[serde(default)]
    pub repos: BTreeMap<String, Vec<u64>>,
    /// Repo -> role -> recent peaks (bytes) of role agents with no issue lock.
    #[serde(default)]
    pub roles: BTreeMap<String, BTreeMap<String, Vec<u64>>>,
    /// Scope unit -> attribution and any last sample of a live scope.
    #[serde(default)]
    pub inflight: BTreeMap<String, InFlight>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            repos: BTreeMap::new(),
            roles: BTreeMap::new(),
            inflight: BTreeMap::new(),
        }
    }
}

/// A scope that was live at the previous observation and is gone now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedScope {
    pub scope: String,
    pub repo: String,
    pub issue: Option<u32>,
    pub role: Option<String>,
    pub peak_bytes: u64,
    /// The scope's `memory.max` at its last sample (#12241).
    pub limit_bytes: Option<u64>,
    /// Its `memory.events` counters at its last sample.
    pub events: MemoryEvents,
}

impl EndedScope {
    /// Whether the recorded peak is clipped at the limit ([`is_clipped`]).
    #[must_use]
    pub fn clipped(&self) -> bool {
        is_clipped(self.peak_bytes, self.limit_bytes, self.events)
    }
}

/// A scope's memory facts at its end, for the failure classifiers (#16273):
/// the peak, the applied limit and the `memory.events` counters, from
/// whichever source last saw them. All three are monotonic within one scope,
/// so two readings combine field by field by maximum ([`ScopeMemory::max`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScopeMemory {
    pub peak_bytes: u64,
    /// The scope's `memory.max`; `None` = no limit.
    pub limit_bytes: Option<u64>,
    pub events: MemoryEvents,
}

impl ScopeMemory {
    /// Whether the scope ran into its memory ceiling: the kernel OOM-killed a
    /// process in it, or — no kill counted at the last read — it had a limit
    /// and its usage touched it (`memory.events` `max`). A SIGKILL-shaped
    /// death (a signal 9, the reaper's or the wrapper's 137) with this behind
    /// it is a `memory-ceiling` death
    /// (`observability::lifecycle::MEMORY_CEILING_CLASS`), never a bare
    /// `killed-by-signal` or `exit-137`. Without either — a plain SIGKILL —
    /// it is not.
    #[must_use]
    pub fn hit_ceiling(&self) -> bool {
        self.events.oom_kill > 0 || (self.limit_bytes.is_some() && self.events.max > 0)
    }

    /// The larger of `self` and `other`, field by field.
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        Self {
            peak_bytes: self.peak_bytes.max(other.peak_bytes),
            limit_bytes: self.limit_bytes.or(other.limit_bytes),
            events: MemoryEvents {
                max: self.events.max.max(other.events.max),
                oom_kill: self.events.oom_kill.max(other.events.oom_kill),
            },
        }
    }

    /// The ceiling and the peak as the park comment names them:
    /// `MemoryMax=<limit>, peak=<peak>` (`MemoryMax=none` without a limit).
    #[must_use]
    pub fn describe(&self) -> String {
        let limit = self
            .limit_bytes
            .map_or_else(|| "none".to_string(), |l| l.to_string());
        format!("MemoryMax={limit}, peak={}", self.peak_bytes)
    }
}

impl From<ScopeSample> for ScopeMemory {
    fn from(sample: ScopeSample) -> Self {
        Self {
            peak_bytes: sample.peak,
            limit_bytes: sample.limit,
            events: sample.events,
        }
    }
}

impl From<&InFlight> for ScopeMemory {
    fn from(f: &InFlight) -> Self {
        Self {
            peak_bytes: f.peak_bytes,
            limit_bytes: f.limit_bytes,
            events: MemoryEvents {
                max: f.events_max,
                oom_kill: f.oom_kills,
            },
        }
    }
}

impl From<&EndedScope> for ScopeMemory {
    fn from(e: &EndedScope) -> Self {
        Self {
            peak_bytes: e.peak_bytes,
            limit_bytes: e.limit_bytes,
            events: e.events,
        }
    }
}

/// At most this many ended scopes' memory facts are remembered for
/// [`scope_memory_at_end`] before the table is reset.
const MAX_REMEMBERED_ENDED: usize = 4 * 256;

/// The scopes the tick has already folded, by unit name: a step's end often
/// runs after that fold ([`record_tick`]), when the scope's cgroup and its
/// `inflight` entry are both gone, and this is the last place its facts live.
fn ended_memory() -> &'static std::sync::Mutex<BTreeMap<String, ScopeMemory>> {
    static ENDED: std::sync::OnceLock<std::sync::Mutex<BTreeMap<String, ScopeMemory>>> =
        std::sync::OnceLock::new();
    ENDED.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

/// Remember `e`'s memory facts for the failure classifiers ([`emit_ended`]).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn remember_ended(e: &EndedScope) {
    let mut ended = ended_memory()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if ended.len() >= MAX_REMEMBERED_ENDED {
        ended.clear();
    }
    ended.insert(e.scope.clone(), ScopeMemory::from(e));
}

/// A scope's memory facts at its end (#16273), for the failure classifiers.
/// The cgroup itself while it still exists (a step's end often runs before
/// systemd collects the empty scope) — else the last sample a tick took:
/// the ended record the tick folded ([`record_tick`]), else the persisted
/// `inflight` entry ([`store_path`]); every source found is combined by
/// maximum. `None` when nothing saw the scope: a run outside a scope, or a
/// non-Linux host. Local reads only.
#[must_use]
pub fn scope_memory_at_end(unit: &str) -> Option<ScopeMemory> {
    if unit.is_empty() || unit.contains('/') || unit.contains("..") {
        return None;
    }
    #[cfg(target_os = "linux")]
    let direct = agents_slice_dir()
        .and_then(|slice| read_scope_sample(&slice, unit))
        .map(ScopeMemory::from);
    #[cfg(not(target_os = "linux"))]
    let direct: Option<ScopeMemory> = None;
    let remembered = ended_memory()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(unit)
        .copied();
    let persisted = store_path().and_then(|path| persisted_scope_memory(&path, unit));
    combine_memory(direct, remembered, persisted)
}

fn persisted_scope_memory(path: &Path, unit: &str) -> Option<ScopeMemory> {
    let store = load(path);
    let entry = store.inflight.get(unit).filter(|f| f.sampled)?;
    Some(ScopeMemory::from(entry))
}

/// [`scope_memory_at_end`]'s pure core: the readings every source found, by
/// maximum; `None` when no source saw the scope.
fn combine_memory(
    direct: Option<ScopeMemory>,
    remembered: Option<ScopeMemory>,
    persisted: Option<ScopeMemory>,
) -> Option<ScopeMemory> {
    direct
        .into_iter()
        .chain(remembered)
        .chain(persisted)
        .reduce(ScopeMemory::max)
}

/// A live agent scope handed to [`observe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveScope {
    pub scope: String,
    pub repo: String,
    /// `None` for a scope found only by [`discover_scopes`] (a role agent).
    pub issue: Option<u32>,
    /// The issue step's role from the lock, or a live role run's ([`attach_roles`]).
    pub role: Option<String>,
}

/// Parse a cgroup v2 single-value file (`memory.peak`, `memory.current`).
/// `max` and garbage are `None`.
#[must_use]
pub fn parse_cgroup_bytes(contents: &str) -> Option<u64> {
    contents.trim().parse().ok()
}

/// The repo's observed high-water mark (bytes), if it has history.
#[must_use]
pub fn high_water_bytes(samples: &[u64]) -> Option<u64> {
    samples.iter().copied().max().filter(|&b| b > 0)
}

fn push_sample(hist: &mut Vec<u64>, peak: u64) {
    hist.push(peak);
    if hist.len() > HISTORY_LEN {
        let excess = hist.len() - HISTORY_LEN;
        hist.drain(..excess);
    }
}

/// Fold a scope's peak into history: role agents with a known role go to
/// `roles[repo][role]`, sweeps and role-unknown scopes to `repos[repo]`.
/// Not folded: a scope that ran into the fixed backstop (#16271), when
/// `backstop_bytes` is this host's — it was killed at the ceiling, so its
/// peak is the cap, not the build's need.
fn fold_history(store: &mut Store, f: &InFlight, backstop_bytes: Option<u64>) {
    if f.peak_bytes == 0 {
        return;
    }
    if f.clipped() && f.limit_bytes == backstop_bytes {
        return;
    }
    match (&f.role, f.issue) {
        (Some(role), None) => push_sample(
            store
                .roles
                .entry(f.repo.clone())
                .or_default()
                .entry(role.clone())
                .or_default(),
            f.peak_bytes,
        ),
        _ => push_sample(store.repos.entry(f.repo.clone()).or_default(), f.peak_bytes),
    }
}

impl InFlight {
    /// Take `l`'s attribution. A step's lock can disappear before systemd
    /// collects its cgroup, so a discovery-only sighting never replaces what
    /// a lock said.
    fn identify(&mut self, l: &LiveScope) {
        let claimed = l.issue.is_some();
        let unclaimed = self.issue.is_none() && (l.role.is_some() || self.role.is_none());
        if claimed || unclaimed {
            self.repo.clone_from(&l.repo);
            self.issue = l.issue;
            self.role.clone_from(&l.role);
        }
    }
}

/// Fold an ended scope into history. `None` for one never measured: its
/// identity alone is no record.
fn end_scope(
    store: &mut Store,
    scope: String,
    f: InFlight,
    backstop_bytes: Option<u64>,
) -> Option<EndedScope> {
    if !f.sampled {
        return None;
    }
    fold_history(store, &f, backstop_bytes);
    Some(EndedScope {
        scope,
        limit_bytes: f.limit_bytes,
        events: MemoryEvents {
            max: f.events_max,
            oom_kill: f.oom_kills,
        },
        repo: f.repo,
        issue: f.issue,
        role: f.role,
        peak_bytes: f.peak_bytes,
    })
}

/// Fold one observation tick into `store`. `read` returns `(peak, current)`
/// bytes for a scope, or `None` when its cgroup files are unavailable.
/// Claimed scopes keep their identity before the first read. A failed read
/// leaves any previous sample in place. Once a scope leaves the live set
/// (claim locks and discovered cgroups), its measured peak is folded into
/// history and returned once.
pub fn observe(
    store: &mut Store,
    live: &[LiveScope],
    read: impl Fn(&str) -> Option<(u64, u64)>,
) -> Vec<EndedScope> {
    observe_samples(store, live, |s| read(s).map(ScopeSample::from), None)
}

/// [`observe`] with full [`ScopeSample`]s: the limit and `memory.events`
/// counters ride along to the ended scope (#12241). `backstop_bytes` is this
/// host's fixed backstop (#16271), which a clipped scope is not folded under.
pub fn observe_samples(
    store: &mut Store,
    live: &[LiveScope],
    read: impl Fn(&str) -> Option<ScopeSample>,
    backstop_bytes: Option<u64>,
) -> Vec<EndedScope> {
    for l in live {
        let sample = read(&l.scope);
        if sample.is_none() && l.issue.is_none() && l.role.is_none() {
            continue;
        }
        let f = store.inflight.entry(l.scope.clone()).or_default();
        f.identify(l);
        let Some(sample) = sample else { continue };
        f.sampled = true;
        f.peak_bytes = f.peak_bytes.max(sample.peak);
        f.current_bytes = sample.current;
        f.limit_bytes = sample.limit;
        // `memory.events` counters are monotonic; never let a reset read lose one.
        f.events_max = f.events_max.max(sample.events.max);
        f.oom_kills = f.oom_kills.max(sample.events.oom_kill);
    }
    let gone: Vec<String> = store
        .inflight
        .keys()
        .filter(|k| !live.iter().any(|l| &l.scope == *k))
        .cloned()
        .collect();
    gone.into_iter()
        .filter_map(|scope| {
            let f = store.inflight.remove(&scope)?;
            end_scope(store, scope, f, backstop_bytes)
        })
        .collect()
}

/// Stamp each issue-less scope in `scopes` with the role of the live role run
/// whose `scope_unit` matches. `runs` is `(scope_unit, role)` pairs (from
/// `roll_pause::live_runs::snapshot()`); non-matching scopes keep `None`.
pub fn attach_roles(scopes: &mut [LiveScope], runs: &[(String, String)]) {
    for s in scopes.iter_mut().filter(|s| s.issue.is_none()) {
        if let Some((_, role)) = runs.iter().find(|(unit, _)| unit == &s.scope) {
            s.role = Some(role.clone());
        }
    }
}

/// Store location: `$LOOM_RAM_PEAKS_PATH`, else `$HOME/.loom/ram-peaks.json`.
#[must_use]
pub fn store_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(PEAKS_PATH_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".loom").join("ram-peaks.json"))
}

/// Why a store file could not be used as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The file exists but does not parse.
    Unparseable,
    /// The file was written by a newer format than this build supports.
    NewerVersion(u32),
}

/// Load the store. A missing file is an empty store; a file that exists but
/// does not parse, or carries a newer `version`, is an error so the caller
/// never overwrites it (#11182).
pub fn load_checked(path: &Path) -> Result<Store, LoadError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::default()),
        Err(_) => return Err(LoadError::Unparseable),
    };
    let mut store: Store = serde_json::from_str(&raw).map_err(|_| LoadError::Unparseable)?;
    if store.version > STORE_VERSION {
        return Err(LoadError::NewerVersion(store.version));
    }
    store.version = STORE_VERSION;
    Ok(store)
}

/// Load the store for read-only use; any unreadable file is an empty store
/// (no history).
#[must_use]
pub fn load(path: &Path) -> Store {
    load_checked(path).unwrap_or_default()
}

/// Atomically persist the store (best effort).
pub fn save(path: &Path, store: &Store) {
    let Ok(json) = serde_json::to_string_pretty(store) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Repo key for a workspace root: its directory name.
#[must_use]
pub fn repo_key(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| root.display().to_string())
}

/// The systemd slice `spawn-claude.sh` puts every agent scope in.
pub const AGENTS_SLICE: &str = "loom-agents.slice";

/// Relative cgroup path of a systemd slice unit. Dashes in a slice name encode
/// its parent chain (systemd.slice(5)), so `loom-agents.slice` lives at
/// `loom.slice/loom-agents.slice`, not directly under the user manager.
#[must_use]
pub fn slice_cgroup_path(slice: &str) -> Option<PathBuf> {
    let stem = slice.strip_suffix(".slice")?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    Some(
        (0..parts.len())
            .map(|i| format!("{}.slice", parts[..=i].join("-")))
            .collect(),
    )
}

/// The cgroup v2 directory holding [`AGENTS_SLICE`] scopes for `uid`, under the
/// cgroup mount `cgroup_root`.
#[must_use]
pub fn agents_slice_dir_in(cgroup_root: &Path, uid: u32) -> Option<PathBuf> {
    Some(
        cgroup_root
            .join(format!("user.slice/user-{uid}.slice/user@{uid}.service"))
            .join(slice_cgroup_path(AGENTS_SLICE)?),
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn agents_slice_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    agents_slice_dir_in(Path::new("/sys/fs/cgroup"), uid)
}

/// Read `(memory.peak, memory.current)` of `scope` under `slice_dir`.
#[must_use]
pub fn read_scope(slice_dir: &Path, scope: &str) -> Option<(u64, u64)> {
    if scope.contains('/') || scope.contains("..") {
        return None;
    }
    let dir = slice_dir.join(scope);
    let peak = parse_cgroup_bytes(&std::fs::read_to_string(dir.join("memory.peak")).ok()?)?;
    let current = std::fs::read_to_string(dir.join("memory.current"))
        .ok()
        .and_then(|s| parse_cgroup_bytes(&s))
        .unwrap_or(0);
    Some((peak, current))
}

/// Read a full [`ScopeSample`] of `scope` under `slice_dir`: [`read_scope`]
/// plus `memory.max` (`max` or unreadable = no limit) and `memory.events`
/// (unreadable = zero counters) (#12241).
#[must_use]
pub fn read_scope_sample(slice_dir: &Path, scope: &str) -> Option<ScopeSample> {
    let (peak, current) = read_scope(slice_dir, scope)?;
    let dir = slice_dir.join(scope);
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).ok();
    Some(ScopeSample {
        peak,
        current,
        limit: read("memory.max").and_then(|s| parse_cgroup_bytes(&s)),
        events: read("memory.events")
            .map(|s| parse_memory_events(&s))
            .unwrap_or_default(),
    })
}

/// Agent scope units directly under `slice_dir`: every `loom-agent-*.scope`
/// directory except `spawn-claude.sh`'s probe scopes, sorted.
#[must_use]
pub fn list_agent_scopes(slice_dir: &Path) -> Vec<String> {
    try_list_agent_scopes(slice_dir).unwrap_or_default()
}

/// The host census must distinguish an unreadable slice from an empty one.
pub(crate) fn try_list_agent_scopes(slice_dir: &Path) -> std::io::Result<Vec<String>> {
    let entries = std::fs::read_dir(slice_dir)?;
    let mut out: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n.starts_with(AGENT_SCOPE_PREFIX)
                && n.ends_with(".scope")
                && !n.starts_with(PROBE_SCOPE_PREFIX)
        })
        .collect();
    out.sort();
    Ok(out)
}

/// The workspace a scope's processes run in: the first pid in its
/// `cgroup.procs` whose working directory (`cwd_of`) lies under one of
/// `roots` (the deepest root wins). `None` when no process maps to a root.
#[must_use]
pub fn scope_workspace(
    slice_dir: &Path,
    scope: &str,
    roots: &[PathBuf],
    cwd_of: impl Fn(u32) -> Option<PathBuf>,
) -> Option<String> {
    let procs = std::fs::read_to_string(slice_dir.join(scope).join("cgroup.procs")).ok()?;
    let canon: Vec<(usize, PathBuf)> = roots
        .iter()
        .enumerate()
        .flat_map(|(i, r)| {
            std::iter::once((i, r.clone())).chain(r.canonicalize().ok().map(|c| (i, c)))
        })
        .collect();
    procs
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter_map(&cwd_of)
        .find_map(|cwd| {
            canon
                .iter()
                .filter(|(_, r)| cwd.starts_with(r))
                .max_by_key(|(_, r)| r.components().count())
                .map(|(i, _)| repo_key(&roots[*i]))
        })
}

/// The agent scopes under `slice_dir` that `known` (the issue-lock scopes)
/// does not already cover — role agents, chiefly — each attributed to its
/// workspace via [`scope_workspace`], else to [`UNATTRIBUTED_REPO`].
#[must_use]
pub fn discover_scopes(
    slice_dir: &Path,
    roots: &[PathBuf],
    known: &[LiveScope],
    cwd_of: impl Fn(u32) -> Option<PathBuf>,
) -> Vec<LiveScope> {
    list_agent_scopes(slice_dir)
        .into_iter()
        .filter(|s| !known.iter().any(|k| &k.scope == s))
        .map(|scope| {
            let repo = scope_workspace(slice_dir, &scope, roots, &cwd_of)
                .unwrap_or_else(|| UNATTRIBUTED_REPO.to_string());
            LiveScope {
                scope,
                repo,
                issue: None,
                role: None,
            }
        })
        .collect()
}

/// Emit the per-scope peak as telemetry (metric + log line). Only
/// [`record_tick`]'s Linux branch calls it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn emit_ended(e: &EndedScope, roots: &[PathBuf]) {
    // #16273: the step's end reads these back when it classifies the death.
    remember_ended(e);
    let who = e.issue.map_or_else(
        || format!("role agent {}", e.role.as_deref().unwrap_or("unknown")),
        |n| format!("issue #{n}"),
    );
    let limit = e
        .limit_bytes
        .map_or_else(|| "no MemoryMax".to_string(), |l| format!("MemoryMax {l} bytes"));
    log::info!(
        "ram_peaks: scope {} ({who}, repo {}) peaked at {} bytes ({:.2} GiB); {limit}, \
         memory.events max={} oom_kill={}{}",
        e.scope,
        e.repo,
        e.peak_bytes,
        e.peak_bytes as f64 / GIB as f64,
        e.events.max,
        e.events.oom_kill,
        if e.clipped() {
            " (clipped: not recorded as a peak)"
        } else {
            ""
        }
    );
    let root = roots.iter().find(|r| repo_key(r) == e.repo);
    crate::observability::ops::scope_memory::emit(e, root.map(PathBuf::as_path));
    use crate::telemetry::ops::{MetricName, MetricPoint};
    crate::observability::ops::emit_metrics(vec![MetricPoint::int(
        MetricName::AgentScopePeakMemoryBytes,
        i64::try_from(e.peak_bytes).unwrap_or(i64::MAX),
    )
    .label("repo", e.repo.clone())]);
}

/// Sample every live agent scope of `roots` and fold finished scopes into
/// the peak history ([`live_scopes`] then [`record_tick`]) — the work
/// finder's per-tick call. Recording only: it gates nothing (#12330).
pub fn sample_tick(pool: &std::sync::Arc<crate::workspace_pool::WorkspacePool>, roots: &[PathBuf]) {
    record_tick(&live_scopes(pool, roots), roots);
}

/// The live agent scopes of every managed root — each registry's claim locks'
/// stamped scope units, plus every other `loom-agent-*.scope` under the agents
/// slice ([`discover_scopes`], Linux only), so role agents without an issue
/// lock are sampled too.
#[must_use]
pub fn live_scopes(
    pool: &std::sync::Arc<crate::workspace_pool::WorkspacePool>,
    roots: &[PathBuf],
) -> Vec<LiveScope> {
    let mut out = Vec::new();
    for root in roots {
        let registry = pool.get_or_provision(root);
        let sr = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for a in sr.in_flight_snapshot() {
            if let Some(scope) = a.scope_unit {
                let role = crate::step_role::StepRole::parse_sweep_id(&a.sweep_id)
                    .filter(|(role, item)| *item == a.issue && !role.acts_on_pr())
                    .map(|(role, _)| role.role_name().to_owned());
                out.push(LiveScope {
                    scope,
                    repo: repo_key(root),
                    issue: Some(a.issue),
                    role,
                });
            }
        }
        // A PR step holds `pr-<N>`, whose owner carries no scope unit.
        for (sweep_id, role, issue) in sr.pr_step_snapshot() {
            if let Some(scope) = crate::sweep_registry::resume_handle::scope_unit_of(&sweep_id) {
                out.push(LiveScope {
                    scope,
                    repo: repo_key(root),
                    issue,
                    role: Some(role.role_name().to_owned()),
                });
            }
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(slice) = agents_slice_dir() {
        let cwd_of = |pid: u32| std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
        let extra = discover_scopes(&slice, roots, &out, cwd_of);
        out.extend(extra);
    }
    let runs: Vec<(String, String)> = crate::roll_pause::live_runs::snapshot()
        .into_iter()
        .filter_map(|r| Some((r.scope_unit?, r.role)))
        .collect();
    attach_roles(&mut out, &runs);
    out
}

/// Load, observe and persist one tick against `path`. An existing file that
/// is unreadable (does not parse, or a newer `version`) is left byte-for-byte
/// untouched and WARNed about once per process, so a downgrade-and-upgrade
/// round trip keeps its history. Returns the ended scopes (empty when skipped).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn persist_tick(
    path: &Path,
    live: &[LiveScope],
    read: impl Fn(&str) -> Option<ScopeSample>,
) -> Vec<EndedScope> {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let mut store = match load_checked(path) {
        Ok(s) => s,
        Err(e) => {
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::warn!(
                    "ram_peaks: {} is unreadable ({e:?}); leaving it untouched and not recording peaks",
                    path.display()
                );
            }
            return Vec::new();
        }
    };
    let before = store.clone();
    let ended = observe_samples(&mut store, live, read, host_backstop_mb().map(|mb| mb * MIB));
    if store != before {
        save(path, &store);
    }
    ended
}

/// One observation pass over the live scopes of all managed roots. Reads the
/// cgroup files, updates and persists the store, emits telemetry for ended
/// scopes (`roots` resolves a scope's repo key to its forge slug). Linux only;
/// elsewhere a no-op.
pub fn record_tick(live: &[LiveScope], roots: &[PathBuf]) {
    #[cfg(target_os = "linux")]
    {
        let (Some(path), Some(slice)) = (store_path(), agents_slice_dir()) else {
            return;
        };
        for e in &persist_tick(&path, live, |s| read_scope_sample(&slice, s)) {
            emit_ended(e, roots);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (live, roots);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn live(scope: &str, repo: &str) -> LiveScope {
        LiveScope {
            scope: scope.into(),
            repo: repo.into(),
            issue: Some(1),
            role: None,
        }
    }

    #[test]
    fn parse_cgroup_bytes_handles_max_and_garbage() {
        assert_eq!(parse_cgroup_bytes("12345\n"), Some(12345));
        assert_eq!(parse_cgroup_bytes("max\n"), None);
        assert_eq!(parse_cgroup_bytes(""), None);
    }

    #[test]
    fn observe_records_peak_when_scope_ends_and_keeps_rolling_window() {
        let mut store = Store::default();
        let ended = observe(&mut store, &[live("a.scope", "r")], |_| Some((5 * GIB, GIB)));
        assert!(ended.is_empty());
        // Peak is monotonic even if a later sample is lower.
        observe(&mut store, &[live("a.scope", "r")], |_| Some((3 * GIB, 2 * GIB)));
        assert_eq!(store.inflight["a.scope"].peak_bytes, 5 * GIB);
        let ended = observe(&mut store, &[], |_| None);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].peak_bytes, 5 * GIB);
        assert_eq!(store.repos["r"], vec![5 * GIB]);
        assert!(store.inflight.is_empty());

        for i in 0..(HISTORY_LEN as u64 + 3) {
            observe(&mut store, &[live("b.scope", "r")], |_| Some((i + 1, 0)));
            observe(&mut store, &[], |_| None);
        }
        assert_eq!(store.repos["r"].len(), HISTORY_LEN);
    }

    #[test]
    fn missing_cgroup_retains_identity_without_recording_a_peak() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("peaks.json");
        let unit = "a.scope";
        let claimed = [live(unit, "r")];
        let read = |s: &str| read_scope_sample(temp.path(), s);

        assert!(persist_tick(&path, &claimed, read).is_empty());
        assert_eq!(load(&path).inflight[unit].issue, Some(1));
        assert_eq!(persisted_scope_memory(&path, unit), None);

        // Nothing is emitted when the claim ends without a successful read.
        assert!(persist_tick(&path, &[], read).is_empty());
        let store = load(&path);
        assert!(store.inflight.is_empty());
        assert!(store.repos.is_empty());
        assert!(store.roles.is_empty());
    }

    #[test]
    fn a_measured_zero_reaches_end_lookup_and_telemetry() {
        let unit = "loom-agent-measured-zero.scope";
        let slice = fake_slice(&[(unit, 0, 0, &[])]);
        let path = slice.path().join("peaks.json");
        let claimed = [live(unit, "r")];

        assert!(persist_tick(&path, &claimed, |s| read_scope_sample(slice.path(), s)).is_empty());
        std::fs::remove_dir_all(slice.path().join(unit)).unwrap();
        assert_eq!(persisted_scope_memory(&path, unit), Some(ScopeMemory::default()));

        let ended = persist_tick(&path, &[], |_| None);
        let [scope] = ended.as_slice() else {
            panic!("expected one ended scope");
        };
        let (_, captured) = crate::observability::ops::capture::capture(|| emit_ended(scope, &[]));
        let [crate::telemetry::TelemetryRecord::ScopeMemory(record)] = captured.records.as_slice()
        else {
            panic!("expected one scope.memory record");
        };
        assert_eq!(record.peak_bytes, 0);
        assert_eq!(record.issue, Some(1));
        assert!(load(&path).repos.is_empty());
        assert!(persist_tick(&path, &[], |_| None).is_empty());
    }

    #[test]
    fn slice_cgroup_path_expands_dash_hierarchy() {
        assert_eq!(
            slice_cgroup_path("loom-agents.slice"),
            Some(PathBuf::from("loom.slice/loom-agents.slice"))
        );
        assert_eq!(
            slice_cgroup_path("a-b-c.slice"),
            Some(PathBuf::from("a.slice/a-b.slice/a-b-c.slice"))
        );
        assert_eq!(slice_cgroup_path("plain.slice"), Some(PathBuf::from("plain.slice")));
        assert_eq!(slice_cgroup_path("x.scope"), None);
        assert_eq!(slice_cgroup_path("a--b.slice"), None);
    }

    #[test]
    fn production_path_reads_a_scope_under_the_nested_slice() {
        // Mirror the real cgroup tree that `systemd-run --user --scope
        // --slice=loom-agents.slice` produces and resolve it the way
        // `record_tick` does (via `agents_slice_dir_in`, not a hand-made dir).
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().join(
            "user.slice/user-1000.slice/user@1000.service/loom.slice/loom-agents.slice/loom-agent-1.scope",
        );
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(scope.join("memory.peak"), "9000\n").unwrap();
        std::fs::write(scope.join("memory.current"), "4000\n").unwrap();
        let dir = agents_slice_dir_in(root.path(), 1000).unwrap();
        assert_eq!(read_scope(&dir, "loom-agent-1.scope"), Some((9000, 4000)));
        // The pre-fix flat path (no `loom.slice` parent) must not resolve.
        let flat = root
            .path()
            .join("user.slice/user-1000.slice/user@1000.service/loom-agents.slice");
        assert_eq!(read_scope(&flat, "loom-agent-1.scope"), None);
    }

    #[test]
    fn read_scope_reads_files_and_rejects_traversal() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("loom-agent-1.scope");
        std::fs::create_dir(&s).unwrap();
        std::fs::write(s.join("memory.peak"), "9000\n").unwrap();
        std::fs::write(s.join("memory.current"), "4000\n").unwrap();
        assert_eq!(read_scope(d.path(), "loom-agent-1.scope"), Some((9000, 4000)));
        assert_eq!(read_scope(d.path(), "../x"), None);
    }

    /// A fake agents slice: `(scope, peak, current, pids)` per scope dir.
    fn fake_slice(scopes: &[(&str, u64, u64, &[u32])]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (name, peak, cur, pids) in scopes {
            let s = d.path().join(name);
            std::fs::create_dir(&s).unwrap();
            std::fs::write(s.join("memory.peak"), format!("{peak}\n")).unwrap();
            std::fs::write(s.join("memory.current"), format!("{cur}\n")).unwrap();
            let procs: String = pids.iter().map(|p| format!("{p}\n")).collect();
            std::fs::write(s.join("cgroup.procs"), procs).unwrap();
        }
        d
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn opencode_builder_peak_names_the_step_and_issue() {
        use crate::event_bus::EventBus;
        use crate::step_role::StepRole;
        use crate::sweep_registry::{
            generate_sweep_id, resume_handle::DispatchSession, test_support::write_lock_owner,
            SweepRegistry, SweepRegistryConfig,
        };
        use crate::telemetry::TelemetryRecord;
        use crate::types::SweepKind;
        use crate::workspace_pool::WorkspacePool;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let id = generate_sweep_id(&SweepKind::Step {
            item: 16276,
            role: StepRole::Builder,
        });
        let session = DispatchSession::new(&id, &root, Some("opencode")).unwrap();
        let unit = session.scope_unit.as_deref().unwrap();
        let registry = SweepRegistry::shared(SweepRegistryConfig::new(root.clone()));
        {
            let reg = registry.lock().unwrap();
            write_lock_owner(&reg, 16276, &id, std::process::id());
            reg.stamp_resume_handle_in_lock(16276, &session, None, None);
        }
        let pool = Arc::new(WorkspacePool::new(
            Arc::new(EventBus::new()),
            tokio::runtime::Handle::current(),
        ));
        pool.seed(root.clone(), registry);
        let live = live_scopes(&pool, std::slice::from_ref(&root));

        // A step gone before the first readable sample has no measured peak.
        let mut store = Store::default();
        observe(&mut store, &live, |_| None);
        assert!(observe(&mut store, &[], |_| None).is_empty());

        let slice = fake_slice(&[(unit, 17 * GIB, GIB, &[])]);
        observe_samples(&mut store, &live, |s| read_scope_sample(slice.path(), s), None);
        let ended = observe(&mut store, &[], |_| None);
        let (_, captured) = crate::observability::ops::capture::capture(|| {
            for scope in &ended {
                emit_ended(scope, &[]);
            }
        });
        let [TelemetryRecord::ScopeMemory(record)] = captured.records.as_slice() else {
            panic!("expected one scope.memory record");
        };
        assert_eq!(record.scope, unit);
        assert_eq!(record.issue, Some(16276));
        assert_eq!(record.role, "builder");
        assert_eq!(record.peak_bytes, 17 * GIB);
        assert_eq!(store.repos[&repo_key(&root)], vec![17 * GIB]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn opencode_judge_peak_names_the_step_and_the_issue_its_pr_closes() {
        use crate::event_bus::EventBus;
        use crate::step_role::StepRole;
        use crate::sweep_registry::{
            generate_sweep_id, resume_handle::scope_unit_of, SweepRegistry, SweepRegistryConfig,
        };
        use crate::types::SweepKind;
        use crate::workspace_pool::WorkspacePool;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let registry = SweepRegistry::shared(SweepRegistryConfig::new(root.clone()));
        let mut units = Vec::new();
        for (pr, linked) in [(41, Some(16276)), (42, None)] {
            let id = generate_sweep_id(&SweepKind::Step {
                item: pr,
                role: StepRole::Judge,
            });
            let reg = registry.lock().unwrap();
            reg.acquire_pr_lock(pr, &id).unwrap();
            reg.record_pr_lock_issue(pr, linked);
            units.push((scope_unit_of(&id).unwrap(), linked));
        }
        let pool = Arc::new(WorkspacePool::new(
            Arc::new(EventBus::new()),
            tokio::runtime::Handle::current(),
        ));
        pool.seed(root.clone(), registry);
        let live = live_scopes(&pool, std::slice::from_ref(&root));
        for (unit, linked) in units {
            let l = live.iter().find(|l| l.scope == unit).unwrap();
            assert_eq!((l.role.as_deref(), l.issue), (Some("judge"), linked));
        }
    }

    #[test]
    fn a_cgroup_gone_before_its_lock_ends_the_scope_once() {
        let unit = "loom-agent-x.scope";
        let mut claimed = live(unit, "repo");
        claimed.role = Some("builder".into());
        let claimed = [claimed];
        let slice = fake_slice(&[(unit, GIB, GIB, &[])]);
        let read = |s: &str| read_scope(slice.path(), s);
        let mut store = Store::default();
        assert!(observe(&mut store, &claimed, read).is_empty());
        std::fs::remove_dir_all(slice.path().join(unit)).unwrap();

        for _ in 0..9 {
            assert!(observe(&mut store, &claimed, read).is_empty());
        }
        assert!(store.repos.is_empty());
        let ended = observe(&mut store, &[], read);
        assert_eq!(ended.len(), 1);
        assert_eq!((ended[0].issue, ended[0].peak_bytes), (Some(1), GIB));
        assert_eq!(ended[0].role.as_deref(), Some("builder"));
        assert_eq!(store.repos["repo"], vec![GIB]);
        assert!(observe(&mut store, &[], read).is_empty());
    }

    #[test]
    fn a_lock_seen_before_the_first_sample_still_names_the_peak() {
        for issue in [Some(1), None] {
            let unit = "loom-agent-x.scope";
            let mut claimed = live(unit, "repo");
            claimed.role = Some("judge".into());
            claimed.issue = issue;
            let mut store = Store::default();
            assert!(observe(&mut store, &[claimed], |_| None).is_empty());
            let slice = fake_slice(&[(unit, GIB, 0, &[])]);
            let found = discover_scopes(slice.path(), &[], &[], |_| None);
            observe(&mut store, &found, |s| read_scope(slice.path(), s));
            let ended = observe(&mut store, &[], |_| None);
            assert_eq!(ended[0].issue, issue);
            assert_eq!(ended[0].role.as_deref(), Some("judge"));
            assert_eq!(ended[0].repo, "repo");
        }
    }

    #[test]
    fn a_final_sample_after_lock_release_keeps_the_issue_attribution() {
        let unit = "loom-agent-step-builder-1-123.scope";
        let mut claimed = live(unit, "repo");
        claimed.role = Some("builder".into());
        let mut store = Store::default();
        observe(&mut store, &[claimed], |_| Some((GIB, GIB)));

        // systemd can still expose the unit with no remaining processes.
        let slice = fake_slice(&[(unit, 2 * GIB, 0, &[])]);
        let found = discover_scopes(slice.path(), &[], &[], |_| None);
        assert_eq!(found[0].repo, UNATTRIBUTED_REPO);
        observe(&mut store, &found, |s| read_scope(slice.path(), s));
        let ended = observe(&mut store, &[], |_| None);
        assert_eq!(ended[0].issue, Some(1));
        assert_eq!(ended[0].role.as_deref(), Some("builder"));
        assert_eq!(ended[0].repo, "repo");
        assert_eq!(store.repos["repo"], vec![2 * GIB]);
    }

    #[test]
    fn discovery_finds_role_scopes_without_an_issue_lock() {
        // One sweep scope known from its issue lock, one Doctor scope running
        // in a `small` worktree, one agent outside every workspace, and a
        // spawn-claude probe scope that is not an agent.
        let slice = fake_slice(&[
            ("loom-agent-10-1.scope", GIB, GIB, &[10]),
            ("loom-agent-20-2.scope", 7 * GIB, 3 * GIB, &[20, 21]),
            ("loom-agent-30-3.scope", GIB, GIB, &[30]),
            ("loom-agent-probe-40-4.scope", 0, 0, &[]),
        ]);
        std::fs::write(slice.path().join("not-a-dir.scope"), "").unwrap();
        let roots = vec![PathBuf::from("/w/heavy"), PathBuf::from("/w/small")];
        let cwd = |pid: u32| match pid {
            20 => None, // exited between the procs read and the readlink
            21 => Some(PathBuf::from("/w/small/.loom/worktrees/pr-7")),
            30 => Some(PathBuf::from("/tmp/elsewhere")),
            _ => None,
        };
        let known = vec![LiveScope {
            scope: "loom-agent-10-1.scope".into(),
            repo: "heavy".into(),
            issue: Some(5),
            role: None,
        }];
        let found = discover_scopes(slice.path(), &roots, &known, cwd);
        assert_eq!(
            found,
            vec![
                LiveScope {
                    scope: "loom-agent-20-2.scope".into(),
                    repo: "small".into(),
                    issue: None,
                    role: None,
                },
                LiveScope {
                    scope: "loom-agent-30-3.scope".into(),
                    repo: UNATTRIBUTED_REPO.into(),
                    issue: None,
                    role: None,
                },
            ]
        );

        // Sampling: the role scopes are observed like a sweep, and a finished
        // Doctor's peak lands in its workspace's history.
        let mut store = Store::default();
        let live: Vec<LiveScope> = known.into_iter().chain(found).collect();
        observe(&mut store, &live, |s| read_scope(slice.path(), s));
        assert_eq!(store.inflight["loom-agent-20-2.scope"].issue, None);
        assert_eq!(store.inflight["loom-agent-20-2.scope"].peak_bytes, 7 * GIB);
        let ended = observe(&mut store, &live[..1], |s| read_scope(slice.path(), s));
        assert_eq!(ended.len(), 2);
        assert_eq!(store.repos["small"], vec![7 * GIB]);
        assert_eq!(store.repos[UNATTRIBUTED_REPO], vec![GIB]);
    }

    #[test]
    fn stored_issue_numbers_from_the_previous_schema_still_load() {
        let raw = r#"{"inflight":{"s":{"repo":"r","issue":5,"peak_bytes":1,"current_bytes":1}}}"#;
        let s: Store = serde_json::from_str(raw).unwrap();
        assert_eq!(s.inflight["s"].issue, Some(5));
    }

    #[test]
    fn store_round_trips_and_corrupt_file_is_empty() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub").join("p.json");
        let mut s = Store::default();
        s.repos.insert("r".into(), vec![1, 2]);
        save(&p, &s);
        assert_eq!(load(&p), s);
        std::fs::write(&p, "not json").unwrap();
        assert_eq!(load(&p), Store::default());
    }

    fn role_live(scope: &str, repo: &str, role: Option<&str>) -> LiveScope {
        LiveScope {
            scope: scope.into(),
            repo: repo.into(),
            issue: None,
            role: role.map(Into::into),
        }
    }

    #[test]
    fn role_keyed_history_routes_ended_scopes() {
        let mut runs_scopes = vec![
            role_live("j.scope", "r", None),
            role_live("x.scope", "r", None),
            live("s.scope", "r"),
        ];
        attach_roles(&mut runs_scopes, &[("j.scope".into(), "judge".into())]);
        assert_eq!(runs_scopes[0].role.as_deref(), Some("judge"));
        assert_eq!(runs_scopes[1].role, None);
        assert_eq!(runs_scopes[2].role, None);

        let mut store = Store::default();
        observe(&mut store, &runs_scopes, |_| Some((2 * GIB, GIB)));
        observe(&mut store, &[], |_| None);
        assert_eq!(store.roles["r"]["judge"], vec![2 * GIB]);
        // Role-unknown role scope and the issue-lock scope stay in `repos`.
        assert_eq!(store.repos["r"], vec![2 * GIB, 2 * GIB]);
    }

    /// The v0.19.976 struct definitions, to prove forward-tolerance.
    #[derive(Debug, Deserialize)]
    struct OldInFlight {
        repo: String,
        #[serde(default)]
        issue: Option<u32>,
        peak_bytes: u64,
        current_bytes: u64,
    }
    #[derive(Debug, Default, Deserialize)]
    struct OldStore {
        #[serde(default)]
        repos: BTreeMap<String, Vec<u64>>,
        #[serde(default)]
        inflight: BTreeMap<String, OldInFlight>,
    }

    #[test]
    fn new_store_deserializes_into_the_v0_19_976_structs() {
        let mut s = Store::default();
        s.repos.insert("r".into(), vec![7]);
        s.roles
            .entry("r".into())
            .or_default()
            .insert("judge".into(), vec![3]);
        s.inflight.insert(
            "a".into(),
            InFlight {
                repo: "r".into(),
                issue: None,
                peak_bytes: 5,
                current_bytes: 4,
                role: Some("judge".into()),
                sampled: true,
                ..InFlight::default()
            },
        );
        s.inflight.insert(
            "b".into(),
            InFlight {
                repo: "r".into(),
                issue: Some(3),
                ..InFlight::default()
            },
        );
        let json = serde_json::to_string(&s).unwrap();
        let old: OldStore = serde_json::from_str(&json).unwrap();
        assert_eq!(old.repos["r"], vec![7]);
        assert_eq!(old.inflight["a"].peak_bytes, 5);
        assert_eq!(old.inflight["a"].current_bytes, 4);
        assert_eq!(old.inflight["a"].issue, None);
        assert_eq!(old.inflight["b"].issue, Some(3));
        assert_eq!(old.inflight["b"].repo, "r");
        // The old reader tolerates the new sample flag.
        assert_eq!(old.inflight["b"].peak_bytes, 0);
        let b = serde_json::to_value(&s.inflight["b"]).unwrap();
        assert!(b.get("role").is_none());
        assert_eq!(b["sampled"].as_bool(), Some(false));
    }

    #[test]
    fn unparseable_or_newer_store_is_never_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("p.json");
        let l = [live("a.scope", "r")];
        for body in ["not json", r#"{"version":99,"repos":{"r":[1]}}"#] {
            std::fs::write(&p, body).unwrap();
            let ended = persist_tick(&p, &l, |_| Some((GIB, GIB).into()));
            assert!(ended.is_empty());
            assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
        }
        assert_eq!(load_checked(&p), Err(LoadError::NewerVersion(99)));
        // A healthy file is still updated.
        std::fs::write(&p, "{}").unwrap();
        persist_tick(&p, &l, |_| Some((GIB, GIB).into()));
        assert!(load_checked(&p).unwrap().inflight.contains_key("a.scope"));
    }

    #[test]
    fn missing_version_loads_as_current_and_newer_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("p.json");
        std::fs::write(&p, r#"{"repos":{"r":[1]}}"#).unwrap();
        let s = load_checked(&p).unwrap();
        assert_eq!(s.version, STORE_VERSION);
        assert_eq!(s.repos["r"], vec![1]);
        assert_eq!(load_checked(&d.path().join("absent.json")), Ok(Store::default()));
        std::fs::write(&p, format!(r#"{{"version":{}}}"#, STORE_VERSION + 1)).unwrap();
        assert!(matches!(load_checked(&p), Err(LoadError::NewerVersion(_))));
    }

    #[test]
    fn parse_memory_events_reads_max_and_oom_kill() {
        let e = parse_memory_events("low 0\nhigh 0\nmax 37\noom 5\noom_kill 4\noom_group_kill 0\n");
        assert_eq!(
            e,
            MemoryEvents {
                max: 37,
                oom_kill: 4
            }
        );
        assert_eq!(parse_memory_events(""), MemoryEvents::default());
        assert_eq!(
            parse_memory_events("max x\noom_kill\ngarbage line here\noom_kill 2"),
            MemoryEvents {
                max: 0,
                oom_kill: 2
            }
        );
    }

    #[test]
    fn clipped_means_peak_at_the_limit_or_any_limit_event() {
        let none = MemoryEvents::default();
        assert!(!is_clipped(5 * GIB, None, none));
        assert!(!is_clipped(5 * GIB, Some(8 * GIB), none));
        assert!(is_clipped(8 * GIB, Some(8 * GIB), none));
        assert!(is_clipped(
            GIB,
            Some(8 * GIB),
            MemoryEvents {
                max: 1,
                oom_kill: 0
            }
        ));
        assert!(is_clipped(
            GIB,
            Some(8 * GIB),
            MemoryEvents {
                max: 0,
                oom_kill: 1
            }
        ));
    }

    #[test]
    fn no_limit_is_never_clipped_even_with_global_oom_kills() {
        // cgroup v2 `oom_kill` also counts the global OOM killer's kills.
        assert!(!is_clipped(
            13 * GIB,
            None,
            MemoryEvents {
                max: 0,
                oom_kill: 1
            }
        ));
        assert!(!is_clipped(
            13 * GIB,
            None,
            MemoryEvents {
                max: 5,
                oom_kill: 3
            }
        ));
        let f = InFlight {
            peak_bytes: 13 * GIB,
            oom_kills: 2,
            ..InFlight::default()
        };
        assert!(!f.clipped());
    }

    #[test]
    fn classify_limit_names_its_source() {
        let mib = 1024 * 1024;
        let env = |mb| Some((mb, LimitSource::Env));
        let cfg = |mb| Some((mb, LimitSource::Config));
        assert_eq!(classify_limit(None, env(4096), Some(24_985), 4096), LimitSource::None);
        assert_eq!(
            classify_limit(Some(6000 * mib), env(6000), Some(24_985), 4096),
            LimitSource::Env
        );
        assert_eq!(
            classify_limit(Some(6000 * mib), cfg(6000), Some(24_985), 4096),
            LimitSource::Config
        );
        assert_eq!(classify_limit(Some(4096 * mib), None, Some(24_985), 4096), LimitSource::Floor);
        assert_eq!(
            classify_limit(Some(8452 * mib), None, Some(24_985), 4096),
            LimitSource::History
        );
        // An explicit value that is not the applied one is not the source.
        assert_eq!(
            classify_limit(Some(8452 * mib), env(6000), Some(24_985), 4096),
            LimitSource::History
        );
        assert_eq!(
            classify_limit(Some(8452 * mib), cfg(6000), Some(24_985), 4096),
            LimitSource::History
        );
    }

    #[test]
    fn classify_limit_names_the_backstop() {
        let mib = 1024 * 1024;
        assert_eq!(
            classify_limit(Some(24_985 * mib), None, Some(24_985), 4096),
            LimitSource::Backstop
        );
        // Only the host's own backstop, and only a whole-MiB limit.
        assert_eq!(
            classify_limit(Some(24_984 * mib), None, Some(24_985), 4096),
            LimitSource::History
        );
        assert_eq!(
            classify_limit(Some(24_985 * mib + 1), None, Some(24_985), 4096),
            LimitSource::History
        );
        assert_eq!(classify_limit(Some(24_985 * mib), None, None, 4096), LimitSource::History);
        // An explicit value wins over an equal backstop.
        assert_eq!(
            classify_limit(
                Some(24_985 * mib),
                Some((24_985, LimitSource::Env)),
                Some(24_985),
                4096
            ),
            LimitSource::Env
        );
        // A backstop that equals the floor is the backstop.
        assert_eq!(classify_limit(Some(4096 * mib), None, Some(4096), 4096), LimitSource::Backstop);
    }

    #[test]
    fn classify_limit_resolved_reads_the_config_tier() {
        use crate::ram_scope_limit::{resolve, MAX_ENV};
        let mib = 1024 * 1024;
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join(".loom")).unwrap();
        std::fs::write(
            d.path().join(".loom/config.json"),
            r#"{"autonomous":{"agentMemoryMax":6000}}"#,
        )
        .unwrap();
        let none = |_: &str| None;
        let r = resolve(d.path(), &none);
        assert_eq!(classify_resolved(Some(6000 * mib), &r, Some(24_985)), LimitSource::Config);
        // Env wins over config and is labelled `env`.
        let env = |k: &str| (k == MAX_ENV).then(|| "7000".to_string());
        let r = resolve(d.path(), &env);
        assert_eq!(classify_resolved(Some(7000 * mib), &r, Some(24_985)), LimitSource::Env);
        // `auto` (no explicit value) stays history-derived.
        let r = resolve(tempfile::tempdir().unwrap().path(), &none);
        assert_eq!(classify_resolved(Some(8452 * mib), &r, Some(24_985)), LimitSource::History);
        // `backstop` mode applies the host's backstop to every scope.
        std::fs::write(
            d.path().join(".loom/config.json"),
            r#"{"autonomous":{"agentMemoryMax":"backstop"}}"#,
        )
        .unwrap();
        let r = resolve(d.path(), &none);
        assert_eq!(classify_resolved(Some(24_985 * mib), &r, Some(24_985)), LimitSource::Backstop);
    }

    #[test]
    fn scope_role_prefers_the_attached_role_then_the_issue_lock() {
        assert_eq!(scope_role(Some("judge"), None), "judge");
        assert_eq!(scope_role(Some("doctor"), Some(7)), "doctor");
        assert_eq!(scope_role(None, Some(7)), "sweep");
        assert_eq!(scope_role(Some(""), None), "unknown");
        assert_eq!(scope_role(None, None), "unknown");
    }

    #[test]
    fn read_scope_sample_reads_limit_and_events() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("loom-agent-1.scope");
        std::fs::create_dir(&s).unwrap();
        std::fs::write(s.join("memory.peak"), "9000\n").unwrap();
        std::fs::write(s.join("memory.current"), "4000\n").unwrap();
        // No memory.max / memory.events: no limit, zero counters.
        assert_eq!(
            read_scope_sample(d.path(), "loom-agent-1.scope"),
            Some(ScopeSample::from((9000, 4000)))
        );
        std::fs::write(s.join("memory.max"), "max\n").unwrap();
        assert_eq!(
            read_scope_sample(d.path(), "loom-agent-1.scope")
                .unwrap()
                .limit,
            None
        );
        std::fs::write(s.join("memory.max"), "9000\n").unwrap();
        std::fs::write(s.join("memory.events"), "max 3\noom_kill 1\n").unwrap();
        let got = read_scope_sample(d.path(), "loom-agent-1.scope").unwrap();
        assert_eq!(got.limit, Some(9000));
        assert_eq!(
            got.events,
            MemoryEvents {
                max: 3,
                oom_kill: 1
            }
        );
        assert_eq!(read_scope_sample(d.path(), "../x"), None);
    }

    #[test]
    fn ended_scope_carries_limit_and_events_and_a_clipped_peak_is_still_history() {
        let mut store = Store::default();
        store.repos.insert("r".into(), vec![3 * GIB]);
        let l = [live("a.scope", "r")];
        let sample = |events| ScopeSample {
            peak: 4 * GIB,
            current: 4 * GIB,
            limit: Some(4 * GIB),
            events,
        };
        observe_samples(
            &mut store,
            &l,
            |_| {
                Some(sample(MemoryEvents {
                    max: 2,
                    oom_kill: 1,
                }))
            },
            None,
        );
        // A later read with lower counters (never happens in the kernel) loses nothing.
        observe_samples(&mut store, &l, |_| Some(sample(MemoryEvents::default())), None);
        let ended = observe_samples(&mut store, &[], |_| None, None);
        assert_eq!(ended.len(), 1);
        let e = &ended[0];
        assert_eq!(e.limit_bytes, Some(4 * GIB));
        assert_eq!(
            e.events,
            MemoryEvents {
                max: 2,
                oom_kill: 1
            }
        );
        assert!(e.clipped());
        assert_eq!(
            store.repos["r"],
            vec![3 * GIB, 4 * GIB],
            "a clipped peak is still history (a lower bound the cap grows from)"
        );
    }

    #[test]
    fn a_scope_killed_at_the_backstop_is_not_history() {
        // #16271: the backstop is a ceiling, not a measurement. A scope that
        // ran into it was killed at the cap, so its peak is the cap.
        let backstop = 24 * GIB;
        let l = [live("a.scope", "r")];
        let under = |events| ScopeSample {
            peak: backstop,
            current: backstop,
            limit: Some(backstop),
            events,
        };
        let mut store = Store::default();
        store.repos.insert("r".into(), vec![3 * GIB]);
        observe_samples(
            &mut store,
            &l,
            |_| {
                Some(under(MemoryEvents {
                    max: 40,
                    oom_kill: 1,
                }))
            },
            Some(backstop),
        );
        let ended = observe_samples(&mut store, &[], |_| None, Some(backstop));
        assert!(ended[0].clipped());
        assert_eq!(store.repos["r"], vec![3 * GIB], "a kill at the backstop is not folded in");
        assert!(store.inflight.is_empty());

        // Only this host's backstop: the same scope under any other limit is
        // still history.
        let mut store = Store::default();
        let other = Some(backstop + GIB);
        observe_samples(
            &mut store,
            &l,
            |_| {
                Some(under(MemoryEvents {
                    max: 40,
                    oom_kill: 1,
                }))
            },
            other,
        );
        observe_samples(&mut store, &[], |_| None, other);
        assert_eq!(store.repos["r"], vec![backstop]);

        // A peak that reached the backstop without a kill is the cap too.
        let mut store = Store::default();
        observe_samples(&mut store, &l, |_| Some(under(MemoryEvents::default())), Some(backstop));
        observe_samples(&mut store, &[], |_| None, Some(backstop));
        assert!(!store.repos.contains_key("r"), "clipped at the backstop: not folded");
    }

    #[test]
    fn a_scope_under_the_backstop_that_stayed_below_it_is_history() {
        // A 13 GiB compile under a 24 GiB backstop is a genuine peak; it is
        // what lets `auto` learn the real need.
        let backstop = 24 * GIB;
        let mut store = Store::default();
        let l = [live("a.scope", "r")];
        observe_samples(
            &mut store,
            &l,
            |_| {
                Some(ScopeSample {
                    peak: 13 * GIB,
                    current: GIB,
                    limit: Some(backstop),
                    events: MemoryEvents::default(),
                })
            },
            Some(backstop),
        );
        let ended = observe_samples(&mut store, &[], |_| None, Some(backstop));
        assert!(!ended[0].clipped());
        assert_eq!(store.repos["r"], vec![13 * GIB]);
    }

    #[test]
    fn an_unclipped_capped_peak_is_still_history() {
        let mut store = Store::default();
        let l = [live("a.scope", "r")];
        observe_samples(
            &mut store,
            &l,
            |_| {
                Some(ScopeSample {
                    peak: 3 * GIB,
                    current: GIB,
                    limit: Some(8 * GIB),
                    events: MemoryEvents::default(),
                })
            },
            None,
        );
        let ended = observe_samples(&mut store, &[], |_| None, None);
        assert!(!ended[0].clipped());
        assert_eq!(store.repos["r"], vec![3 * GIB]);
    }

    #[test]
    fn a_store_from_before_12241_loads_with_no_limit() {
        let s: Store = serde_json::from_str(
            r#"{"version":1,"inflight":{"a":{"repo":"r","peak_bytes":5,"current_bytes":4}}}"#,
        )
        .unwrap();
        let f = &s.inflight["a"];
        assert_eq!((f.limit_bytes, f.events_max, f.oom_kills), (None, 0, 0));
        assert!(!f.clipped());
    }

    #[test]
    fn a_legacy_zero_is_known_to_have_been_measured() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("peaks.json");
        std::fs::write(
            &path,
            r#"{"version":1,"inflight":{"a.scope":{"repo":"r","peak_bytes":0,"current_bytes":0,"unreadable_ticks":2}}}"#,
        )
        .unwrap();
        assert_eq!(persisted_scope_memory(&path, "a.scope"), Some(ScopeMemory::default()));
        let ended = persist_tick(&path, &[], |_| None);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].peak_bytes, 0);
    }

    #[test]
    fn recovered_reads_update_the_same_scopes_final_peak() {
        let mut store = Store::default();
        let unit = "a.scope";
        let claimed = [live(unit, "r")];
        observe(&mut store, &claimed, |_| Some((5 * GIB, GIB)));
        for _ in 0..5 {
            assert!(observe(&mut store, &claimed, |_| None).is_empty());
        }
        assert!(store.repos.is_empty());
        assert_eq!(store.inflight[unit].peak_bytes, 5 * GIB);

        assert!(observe(&mut store, &claimed, |_| Some((8 * GIB, GIB))).is_empty());
        let ended = observe(&mut store, &[], |_| None);
        assert_eq!(ended.len(), 1);
        assert_eq!((ended[0].issue, ended[0].peak_bytes), (Some(1), 8 * GIB));
        assert_eq!(store.repos["r"], vec![8 * GIB]);
        assert!(store.inflight.is_empty());
        assert!(observe(&mut store, &[], |_| None).is_empty());
    }

    fn memory(peak: u64, limit: Option<u64>, max: u64, oom: u64) -> ScopeMemory {
        ScopeMemory {
            peak_bytes: peak,
            limit_bytes: limit,
            events: MemoryEvents { max, oom_kill: oom },
        }
    }

    /// #16273: an OOM-killed process in the scope is the ceiling; so is a
    /// SIGKILL behind a limit the scope touched; a plain SIGKILL with no
    /// limit event is not, and a kill by the global OOM killer in an
    /// uncapped scope still is (it killed the agent all the same).
    #[test]
    fn hit_ceiling_reads_the_oom_kill_or_a_touched_limit() {
        assert!(memory(8 * GIB, Some(8 * GIB), 12, 1).hit_ceiling());
        assert!(memory(8 * GIB, Some(8 * GIB), 1, 0).hit_ceiling());
        assert!(memory(13 * GIB, None, 0, 1).hit_ceiling());
        assert!(!memory(3 * GIB, Some(8 * GIB), 0, 0).hit_ceiling());
        assert!(!memory(13 * GIB, None, 0, 0).hit_ceiling());
        assert!(!ScopeMemory::default().hit_ceiling());
    }

    #[test]
    fn scope_memory_combines_by_maximum_and_names_ceiling_and_peak() {
        let a = memory(4 * GIB, None, 2, 0);
        let b = memory(3 * GIB, Some(8 * GIB), 0, 1);
        let both = a.max(b);
        assert_eq!(
            both,
            memory(4 * GIB, Some(8 * GIB), 2, 1),
            "peak and counters by maximum, a limit from whichever read one"
        );
        assert_eq!(both.describe(), "MemoryMax=8589934592, peak=4294967296");
        assert_eq!(a.describe(), "MemoryMax=none, peak=4294967296");
        assert_eq!(combine_memory(None, None, None), None);
        assert_eq!(combine_memory(Some(a), None, None), Some(a));
        assert_eq!(combine_memory(None, Some(a), Some(b)), Some(both));
        assert_eq!(combine_memory(Some(both), Some(a), Some(b)), Some(both));
    }

    /// A step's end that runs after the tick folded its scope still reads the
    /// fold's facts; nothing is read for a unit that is not a unit name.
    #[test]
    fn an_ended_scope_is_remembered_for_the_classifiers() {
        let unit = "loom-agent-step-builder-16273-remembered.scope";
        remember_ended(&EndedScope {
            scope: unit.into(),
            repo: "loom".into(),
            issue: Some(16273),
            role: None,
            peak_bytes: 8 * GIB,
            limit_bytes: Some(8 * GIB),
            events: MemoryEvents {
                max: 3,
                oom_kill: 1,
            },
        });
        let got = scope_memory_at_end(unit).expect("the fold's facts");
        assert_eq!(got.peak_bytes, 8 * GIB);
        assert_eq!(got.limit_bytes, Some(8 * GIB));
        assert!(got.hit_ceiling());
        assert_eq!(scope_memory_at_end(""), None);
        assert_eq!(scope_memory_at_end("../x"), None);
        assert_eq!(scope_memory_at_end("a/b.scope"), None);
    }
}
