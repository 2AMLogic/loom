//! Autonomous work-finder loop — forge-polling dispatch of `loom:issue` items
//! (Phase A of epic #3809).
//!
//! The daemon-native work finder is the **core missing brain**: the component
//! that turns a human-approved `loom:issue` into a dispatched build without an
//! operator. Before this loop the Rust `loom-daemon` had no forge poller — its
//! only sweep entry point was the explicit `DispatchSweep` IPC request. The
//! deleted v0.10.0 shepherd brain did this; this module restores it on the
//! daemon runtime.
//!
//! # Shape (mirrors [`crate::epic_supervisor`])
//!
//! Per tick, the loop runs one **step tick**
//! ([`crate::step_dispatch::driver::StepDriver::tick`], #11909): the only
//! item dispatch path since #17567. The step engine lists each repo's open
//! issues and pull requests, classifies every item into the one step its
//! state calls for ([`step_item`]), draws the steps to run under the
//! operator's cap, and spawns each through the registry's step spawn, which
//! flips the claim label, takes the per-item claim lock and starts the
//! rotated-token child. The old `loom:issue`-only scheduling loop that lived
//! here (`tick`, `tick_multi` and their pre-filters) was removed in #17747.
//!
//! # The cap is the operator's setting (#12406)
//!
//! The work finder admits up to `autonomous.workFinder.maxConcurrent`
//! (`LOOM_WORK_FINDER_MAX_CONCURRENT`), re-read every multi-workspace tick
//! ([`configured_max::ConfiguredMaxReloader`], #9060), so an edit hot-applies
//! on the next tick. The env override is the daemon's own process
//! environment, fixed at launch, so while it is set it shadows config until a
//! restart. The effective per-tick concurrency is `min(cap, backlog)`: a tick
//! fills every free slot from the ready rows and defers the rest.
//!
//! Nothing else limits the cap. The automatic terms and secondary caps that
//! used to sit beside it (CPU #4512, tokens #5270, RAM #12330, then disk
//! headroom, per-repo disk admission, the saturation brake, the host-distress
//! breaker, the per-repo cap and the per-tick ramp cap, all #12406) each
//! clamped hosts that had room. The operator steers the cap from fleet config
//! and watches host pressure from outside, through the exported `loom.host.*`
//! disk, RAM and load metrics. What remains are pauses, not caps: the
//! main-health halt, the scheduled drain and roll pauses, the GitHub
//! rate-limit breaker (it protects the API budget), the host-wide launch gap
//! and `spawnConcurrency`, and the one-Champion-merge-per-repo rule. Disk
//! hygiene still runs: the eager reclaim pass fires below the free-disk floor
//! ([`crate::eager_reclaim::tick`]).
//!
//! # Idempotency & fail-safe
//!
//! The loop never reimplements the claim/label/dedup machinery: the step
//! spawn reuses the registry's idempotency key, its per-item `mkdir`-atomic
//! claim lock and its in-flight dedup (an item with a live claim is never
//! drawn twice, even if the forge listing still shows it ready).
//!
//! A forge-query error fails *that* repo's listing only; the step tick
//! counts it and the next tick proceeds normally. One wedged repo never
//! starves the others, and nothing propagates a panic out of the detached
//! loop task.
//!
//! # Why a plain `tokio::spawn` (not a dedicated OS thread)
//!
//! Unlike [`crate::epic_supervisor`], whose concrete dispatcher is
//! spawn-and-wait (`Command::status()` blocks for the whole Architect/Champion
//! process lifetime, holding the #3707 mutex), the registry's spawn paths
//! return quickly: the child is spawned via `Command::spawn` and its handle
//! is left for the reaper to reap later. The finder holds no mutex
//! across a long call, so a plain `tokio::spawn` interval task on the shared
//! daemon runtime is sufficient and correct — matching the reaper task
//! ([`crate::sweep_registry::spawn_reaper_task`]) rather than the epic
//! supervisor's OS-thread machinery.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::capacity::{self, CapacityAdvisory};
use crate::event_bus::EventBus;
use crate::main_health_gate::WorkspaceHealthStates;
use crate::tokens::token_pool_size_at_dir;
use crate::types::Event;
use crate::workspace_pool::WorkspacePool;

// ============================================================================
// Constants
// ============================================================================

/// Environment variable enabling the work-finder loop.
///
/// The finder is **opt-in** — unset or a false-y value keeps it OFF, so the
/// daemon's behavior is byte-for-byte unchanged when the variable is absent —
/// because the loop autonomously dispatches build sweeps (spawning
/// rotated-token children and flipping `loom:issue → loom:building`). Set to
/// `1` / `true` / `yes` / `on` (case-insensitive) to enable.
pub const WORK_FINDER_ENABLE_ENV: &str = "LOOM_WORK_FINDER";

/// Environment variable overriding the work-finder tick interval (seconds).
pub const WORK_FINDER_INTERVAL_ENV: &str = "LOOM_WORK_FINDER_INTERVAL_SECS";

/// Default work-finder tick interval. Much tighter than the epic supervisor's
/// 300s default — the `loom:issue` backlog should drain promptly — while still
/// keeping forge query volume low.
pub const DEFAULT_WORK_FINDER_INTERVAL_SECS: u64 = 60;

/// Environment variable setting the max-concurrency **ceiling**.
///
/// The cap is this value and nothing else (#12406).
pub const WORK_FINDER_MAX_CONCURRENT_ENV: &str = "LOOM_WORK_FINDER_MAX_CONCURRENT";

/// Default max-concurrency cap.
pub const DEFAULT_WORK_FINDER_MAX_CONCURRENT: usize = 3;

/// Environment variable overriding the per-workspace/per-repo **additional**
/// skip-label list (Issue #6685) — a comma-separated list of label names,
/// e.g. `blocked-upstream,needs-vendor-fix`. Overrides
/// `autonomous.workFinder.extraSkipLabels` when set (even to an empty
/// string, which resolves to an empty list — the same "env decides, full
/// stop" precedence [`WORK_FINDER_ENABLE_ENV`] uses, not a soft merge with
/// config). See [`resolve_extra_skip_labels_with_config`].
pub const WORK_FINDER_EXTRA_SKIP_LABELS_ENV: &str = "LOOM_WORK_FINDER_EXTRA_SKIP_LABELS";

pub mod affected_files;
pub mod build_backoff;
pub mod dispatch_plan;
pub mod halt_cause;
mod labels;
pub mod landed_prefilter;
pub mod main_red_autofile;
pub mod main_red_fix;
pub mod open_pr_prefilter;
pub mod operator_priority;
mod ordering;
pub mod ready_queue;
mod recheck_interval;
pub mod startup_gate;
pub mod step_item;
mod tick_line;
pub use tick_line::STALL_LINE_MARKER;
mod supervisor;
mod tick_report;
mod tick_summary;
mod tick_watchdog;
mod tracking_parent;
pub mod vi_cap;
pub mod workspace_draw;
pub use labels::*;
pub use main_red_fix::RedMainLane;
pub use ordering::{candidate_cmp, PriorityCandidate};
pub use tick_report::{
    error_kind::DispatchErrorKind, Admission, CapacityWait, RepoDepth, TickReport,
};
#[cfg(test)]
use tick_summary::reset_last_tick_summary;
pub use tick_summary::{
    last_tick_summary, publish_tick, publish_tick_summary, publish_tick_summary_at,
    publish_tick_summary_with_roots_at, tick_summary, PendingListedQueue,
};

// ============================================================================
// Fetched work facts
// ============================================================================

/// One ready-work candidate fetched from the forge: its issue number and the
/// labels it currently carries (for defensive [`SKIP_LABELS`] filtering).
///
/// Keeping this a plain data struct (no forge I/O) makes the red-main-fix
/// lane ([`main_red_fix::evaluate`]) a pure function of already-fetched data,
/// mirroring the [`crate::epic_supervisor`] design. The step engine's gather
/// materializes these from the forge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    /// The issue number.
    pub number: u32,
    /// The labels currently on the issue.
    pub labels: Vec<String>,
    /// The issue's creation timestamp (`gh`'s `createdAt`, an ISO-8601 string),
    /// used for age ordering (#3946). ISO-8601 sorts chronologically as a plain
    /// string, so oldest-first is `created_at` ascending. `None` (older `gh`
    /// output / a synthetic item) sorts *after* any dated item and falls back to
    /// the issue number as a monotonic-with-creation age proxy.
    pub created_at: Option<String>,
    /// The issue's markdown body, when the listing supplied it (#4827).
    ///
    /// The ETag-cached REST listing already returns it at zero extra cost, and
    /// the self-declared re-check interval marker is read out of it (see
    /// [`Self::recheck_interval`]). `None` (a synthetic item, or a listing
    /// without bodies) simply carries no marker.
    pub body: Option<String>,
    /// The issue's RFC-3339 `updatedAt` timestamp, when the listing supplied
    /// it (Issue #6685) — the ETag-cached REST listing already returns it at
    /// zero extra cost (see [`crate::forge_listing::RestIssue::updated_at`]).
    ///
    /// Used as the "last checked" proxy for [`Self::is_within_recheck_interval`]:
    /// every dispatch (the `loom:issue → loom:building` label flip) and every
    /// sweep pass that appends so much as a comment advances an issue's own
    /// `updatedAt`, so it is a reasonable stand-in for "when was this last
    /// looked at" without the work-finder maintaining its own per-issue
    /// last-dispatch clock. `None` (a synthetic item, or a listing without
    /// timestamps) simply disables the recheck-interval check for that item.
    pub updated_at: Option<String>,
    /// Who filed the issue, when the listing supplied it (#10118). Only a
    /// trusted author's red-main-fix marker admits an unpromoted row (#9548);
    /// `None` (a synthetic item) is never trusted. See [`main_red_fix`].
    pub author: Option<crate::comment_trust::Author>,
    /// Open native sub-issues (#11483); see [`tracking_parent`].
    pub open_sub_issues: Option<u32>,
}

impl WorkItem {
    /// Convenience constructor (no creation timestamp — the item sorts by number
    /// as its age proxy).
    #[must_use]
    pub fn new(number: u32, labels: Vec<String>) -> Self {
        Self::with_created_at(number, labels, None)
    }

    /// Constructor carrying the issue's `createdAt` timestamp for age ordering.
    #[must_use]
    pub fn with_created_at(number: u32, labels: Vec<String>, created_at: Option<String>) -> Self {
        Self {
            number,
            labels,
            created_at,
            body: None,
            updated_at: None,
            author: None,
            open_sub_issues: None,
        }
    }

    /// Builder-style setter for the issue body (#4827).
    #[must_use]
    pub fn with_body(mut self, body: Option<String>) -> Self {
        self.body = body;
        self
    }

    /// Builder-style setter for the issue's `updatedAt` timestamp (#6685).
    #[must_use]
    pub fn with_updated_at(mut self, updated_at: Option<String>) -> Self {
        self.updated_at = updated_at;
        self
    }

    /// True when the issue carries any [`SKIP_LABELS`] entry.
    #[must_use]
    pub fn is_skipped(&self) -> bool {
        self.labels
            .iter()
            .any(|l| SKIP_LABELS.contains(&l.as_str()))
    }

    /// True when the issue carries any [`SKIP_LABELS`] entry OR any of
    /// `extra_skip_labels` (Issue #6685) — a per-workspace/per-repo
    /// configurable list of **additional** skip-label names beyond the
    /// hardcoded [`PARK_LABELS`], resolved via
    /// [`resolve_extra_skip_labels_with_config`]. Lets a repo-local label
    /// (e.g. `blocked-upstream`) that is never going to be renamed to a
    /// `loom:*` label still act as a durable park, without weakening
    /// [`SKIP_LABELS`] itself — [`BUILDING_LABEL`] is never part of
    /// `extra_skip_labels` in the resolved config (see
    /// [`resolve_extra_skip_labels_with_config`]'s doc for the guard), so this
    /// can never re-introduce the `loom:building`-is-never-a-park regression
    /// [`SKIP_LABELS`]'s own doc comment warns against.
    ///
    /// An empty `extra_skip_labels` (the default — no config, no env
    /// override) makes this byte-for-byte [`Self::is_skipped`].
    #[must_use]
    pub fn is_skipped_with_extra(&self, extra_skip_labels: &[String]) -> bool {
        self.is_skipped()
            || self
                .labels
                .iter()
                .any(|l| extra_skip_labels.iter().any(|e| e == l))
    }

    /// How the capability lane (#6893) routes this item, given the capabilities
    /// this worker declares it holds.
    ///
    /// A thin adapter over [`crate::capability::route_mechanical`] — the labels
    /// and body already fetched by the listing, no extra forge read. Returns
    /// [`MechanicalRouting::NotApplicable`](crate::capability::MechanicalRouting::NotApplicable)
    /// for every item that is not a capability-only `loom:blocked` park (#11861),
    /// which is all but a handful.
    #[must_use]
    pub fn mechanical_routing(
        &self,
        held_capabilities: &BTreeSet<String>,
    ) -> crate::capability::MechanicalRouting {
        crate::capability::route_mechanical(&self.labels, self.body.as_deref(), held_capabilities)
    }

    /// This issue's host-affinity constraint (#7456) — the union of its
    /// `loom:host:<id>` labels and `<!-- loom:requires-host=<id> -->` body
    /// markers, with any-of semantics. A thin adapter over
    /// [`crate::host_affinity::host_constraint`], using the labels and body
    /// the listing already fetched (no extra forge read). Empty for the
    /// overwhelmingly common case — an issue that never references this
    /// convention — which makes [`HostConstraint::matches`](crate::host_affinity::HostConstraint::matches)
    /// true for every host.
    #[must_use]
    pub fn host_constraint(&self) -> crate::host_affinity::HostConstraint {
        crate::host_affinity::host_constraint(&self.labels, self.body.as_deref())
    }

    /// True when the issue is skipped, with the `loom:blocked` park made
    /// **capability-aware for capability-only parks** (#6893, AC1; #11795;
    /// re-keyed from `loom:operator` by #11861).
    ///
    /// Identical to [`Self::is_skipped_with_extra`] except for one narrow
    /// exemption: a blocked hold whose body declares capabilities (the
    /// `<!-- loom:capability=<name> -->` markers from #6892) that
    /// `held_capabilities` fully covers, names no blocker in a park record and
    /// carries no decision block, is **not** skipped — it is dispatchable into
    /// the propose-mode lane:
    ///
    /// - A decision (a body decision block) or a named blocker stays
    ///   hard-skipped unconditionally, marker or no marker.
    /// - `loom:operator` (under any name: no role acts on it), `loom:frozen`,
    ///   [`BUILDING_LABEL`] and any `extra_skip_labels` entry veto the
    ///   exemption outright — it only ever relaxes the blocked hold, never any
    ///   other reason to skip.
    /// - No declaration, an unrecognized value, or a capability this worker does
    ///   not hold all leave the item skipped (fail-closed).
    ///
    /// **An empty `held_capabilities` — the default on every host, since
    /// [`crate::capability::held_capabilities`] reads an environment variable
    /// nobody sets by default — makes this byte-for-byte
    /// [`Self::is_skipped_with_extra`].** The lane is opt-in per host and inert
    /// until a host opts in.
    #[must_use]
    pub fn is_skipped_with_capabilities(
        &self,
        extra_skip_labels: &[String],
        held_capabilities: &BTreeSet<String>,
    ) -> bool {
        let skipped = self.is_skipped_with_extra(extra_skip_labels);
        if !skipped || held_capabilities.is_empty() {
            // Fast path: nothing to relax, or no worker declaration at all.
            return skipped;
        }
        // The exemption may only cancel the blocked hold (any of its names).
        // If any OTHER skip reason applies, the item stays skipped.
        let other_skip_reason = self.labels.iter().any(|l| {
            (SKIP_LABELS.contains(&l.as_str()) && !labels::BLOCKED_HOLD_NAMES.contains(&l.as_str()))
                || extra_skip_labels.iter().any(|e| e == l)
        });
        if other_skip_reason {
            return true;
        }
        !self.mechanical_routing(held_capabilities).is_dispatchable()
    }
}

// ============================================================================
// Source + dispatcher traits
// ============================================================================

/// Fetches the ready-to-build `loom:issue` items the finder iterates each tick.
///
/// Abstracting the forge read behind a trait lets the concrete `gh` query
/// evolve independently — exactly as
/// [`crate::epic_supervisor::EpicSource`] does.
pub trait WorkSource {
    /// Return one [`WorkItem`] per open `loom:issue`.
    ///
    /// # Errors
    ///
    /// Returns an error when the forge query fails. The caller logs it and
    /// retries on the next tick — the error is never fatal.
    fn list_ready_issues(&mut self) -> Result<Vec<WorkItem>>;

    /// Whether the last [`Self::list_ready_issues`] returned this repo's
    /// whole queue (#11139). `false` when it returned only the rows it could
    /// read (a later page failed, the page cap, a mid-walk change): the tick
    /// records the repo in [`TickReport::listing_incomplete`]. A source that
    /// cannot fall short keeps the default.
    fn listing_complete(&self) -> bool {
        true
    }
}

/// The red-main-fix lane's view of one workspace's registry
/// ([`main_red_fix::evaluate`]).
///
/// Item dispatch itself is the step engine's ([`crate::step_dispatch`],
/// #11909): since #17567 nothing schedules a sweep through this trait. What
/// remains is what the lane asks of the workspace — its in-flight sweeps (a
/// fix already running is not waiting), whether CI reads `main` red when the
/// main-health gate is off, and the lane's two operator-facing actions.
pub trait WorkDispatcher {
    /// The set of issue numbers that currently have a live (`Running`)
    /// sweep — the authoritative "already in-flight" view.
    fn in_flight(&self) -> HashSet<u32>;

    /// Whether this workspace's `main` is red by its latest CI conclusion —
    /// the red-main-fix lane's fallback when the main-health gate is disabled
    /// for the repo (#9244). Consulted only when the repo has a
    /// marker-bearing candidate. Defaults to `false` (no boost).
    fn main_red_via_ci(&self) -> bool {
        false
    }

    /// The red-main-fix escalation (#10118): `waiting` is this repo's
    /// marker-bearing candidates on a red `main` (empty when `red` is false).
    /// The production dispatcher alerts the operator once per fix left
    /// unclaimed past the threshold. Defaults to a no-op.
    fn escalate_red_fix(&mut self, _red: bool, _waiting: &[u32]) {}

    /// File, reuse or close this repo's auto-filed red-main fix issue
    /// (#11766, [`main_red_autofile`]). Defaults to a no-op.
    fn autofile_red_main(&mut self, _lane: RedMainLane) {}
}

// ============================================================================
// Env-var configuration helpers
// ============================================================================

/// Env override for the tick interval — `None` when unset, zero, or
/// unparseable (a zero-interval busy loop is never useful).
fn env_interval_secs() -> Option<u64> {
    crate::env_flag::env_positive(WORK_FINDER_INTERVAL_ENV)
}

/// Env override for the max-concurrency ceiling — `None` when unset, zero, or
/// unparseable (a zero cap would dispatch nothing, defeating the loop).
fn env_max_concurrent() -> Option<usize> {
    crate::env_flag::env_positive(WORK_FINDER_MAX_CONCURRENT_ENV)
}

/// Resolve the tick interval from [`WORK_FINDER_INTERVAL_ENV`], falling back to
/// [`DEFAULT_WORK_FINDER_INTERVAL_SECS`]. A zero or unparseable value falls back
/// to the default (a zero-interval busy loop is never useful).
#[must_use]
pub fn resolve_interval() -> Duration {
    env_interval_secs()
        .map_or_else(|| Duration::from_secs(DEFAULT_WORK_FINDER_INTERVAL_SECS), Duration::from_secs)
}

// ============================================================================
// Config-file configuration (.loom/config.json → autonomous.workFinder)
// ============================================================================
//
// WorkFinderConfig / read_work_finder_config / the deprecated-CPU-knob notice
// live in their own file, `config.rs` (Issue #9034), as `configured_max` below
// does. Pure move, re-exported here so every existing `WorkFinderConfig` /
// `read_work_finder_config` reference in this file and its siblings is
// unchanged.
pub mod config;
pub use config::{
    deprecated_cpu_knob_notice, read_work_finder_config, warn_deprecated_cpu_knobs,
    WorkFinderConfig, DEPRECATED_CPU_CONFIG_KEYS, DEPRECATED_CPU_ENV_VARS,
};

/// Resolve whether the loop is enabled with precedence **env > config >
/// default(false)**. When [`WORK_FINDER_ENABLE_ENV`] is *set* (to any value) it
/// decides (truthy enables, anything else disables); when unset the config
/// `enabled` flag decides; absent config leaves it off (opt-in, zero behavior
/// change).
#[must_use]
pub fn resolve_enabled(config: &WorkFinderConfig) -> bool {
    crate::env_flag::env_flag(WORK_FINDER_ENABLE_ENV)
        .or(config.enabled)
        .unwrap_or(false)
}

/// Resolve the tick interval with precedence **env > config > default**.
#[must_use]
pub fn resolve_interval_with_config(config: &WorkFinderConfig) -> Duration {
    env_interval_secs()
        .or(config.interval_secs)
        .map_or_else(|| Duration::from_secs(DEFAULT_WORK_FINDER_INTERVAL_SECS), Duration::from_secs)
}

/// Resolve the max-concurrency ceiling with precedence **env > config >
/// default**.
#[must_use]
pub fn resolve_max_concurrent_with_config(config: &WorkFinderConfig) -> usize {
    resolve_max_concurrent_with_source(config).0
}

/// Which layer supplied a resolved **env > config > default** knob — surfaced
/// in startup/tick logs (#6203) so an operator can tell whether an observed
/// ceiling came from `LOOM_WORK_FINDER_MAX_CONCURRENT`, the committed
/// `autonomous.workFinder.maxConcurrent`, or the built-in fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    /// The env var override was set (and valid).
    Env,
    /// No env override; `.loom/config.json` supplied the value.
    Config,
    /// Neither env nor config set it; the built-in default applies.
    Default,
}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ConfigSource::Env => "env",
            ConfigSource::Config => "config",
            ConfigSource::Default => "default",
        })
    }
}

/// Resolve the max-concurrency ceiling with precedence **env > config >
/// default**, naming which layer supplied the value (#6203). The companion of
/// [`resolve_max_concurrent_with_config`] for call sites — the startup log
/// line and the per-tick hot-reload below — that need to report *why* the
/// ceiling is what it is, not just the number.
#[must_use]
pub fn resolve_max_concurrent_with_source(config: &WorkFinderConfig) -> (usize, ConfigSource) {
    if let Some(v) = env_max_concurrent() {
        (v, ConfigSource::Env)
    } else if let Some(v) = config.max_concurrent {
        (v, ConfigSource::Config)
    } else {
        (DEFAULT_WORK_FINDER_MAX_CONCURRENT, ConfigSource::Default)
    }
}

/// Parse a comma-separated label list from [`WORK_FINDER_EXTRA_SKIP_LABELS_ENV`],
/// trimming whitespace and dropping empty entries. `Some(vec![])` for a set-but-
/// empty env var (still "env decides"); `None` when the var is unset.
fn env_extra_skip_labels() -> Option<Vec<String>> {
    std::env::var(WORK_FINDER_EXTRA_SKIP_LABELS_ENV)
        .ok()
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
}

/// Resolve the per-workspace/per-repo **additional** skip-label list with
/// precedence **env ([`WORK_FINDER_EXTRA_SKIP_LABELS_ENV`]) > config
/// (`autonomous.workFinder.extraSkipLabels`) > default (`[]`)** (Issue #6685)
/// — the same precedence every other `autonomous.workFinder.*` knob in this
/// module uses (see [`read_work_finder_config`]), not a new scheme.
///
/// Resolved once per workspace (a static per-repo label list, not a
/// live-changing input), then read where an item is classified
/// (`step_dispatch::gather`, `step_dispatch::doctor_grant`).
///
/// **Never returns [`BUILDING_LABEL`]**, even if an operator's config or env
/// var names it — defensively filtered out here so a misconfiguration can
/// never weaken the invariant [`SKIP_LABELS`]'s own doc comment states:
/// `loom:building` legitimately marks the daemon's own in-flight claim and
/// must never be treated as a park, or the watchdogs' cancel-and-re-dispatch
/// and the reaper's checkpoint-resume both break.
#[must_use]
pub fn resolve_extra_skip_labels_with_config(config: &WorkFinderConfig) -> Vec<String> {
    let resolved = env_extra_skip_labels()
        .or_else(|| config.extra_skip_labels.clone())
        .unwrap_or_default();
    resolved
        .into_iter()
        .filter(|l| l != BUILDING_LABEL)
        .collect()
}

// ============================================================================
// Runtime wiring — the loop runs on the shared daemon runtime
// ============================================================================

/// Spawn the **multi-workspace** work-finder loop (#3928) on the shared daemon
/// runtime.
///
/// Every tick it:
///
/// 1. Re-reads the machine-level
///    [`WorkspaceRegistry`](crate::workspace_registry::WorkspaceRegistry) and
///    resolves
///    [`effective_roots`](crate::workspace_registry::WorkspaceRegistry::effective_roots)
///    against
///    `fallback_root` — an **empty** registry yields `vec![fallback_root]`
///    (today's single-workspace behavior); a populated one yields the registered
///    roots. Re-reading each tick — and provisioning any new root — happens in
///    `registry_refresh::refresh_local_workspace_state`, called BEFORE the
///    rate-limit breaker
///    check (#8121), so `loom-daemon workspace add|remove|set-weight` is
///    hot-applied without a daemon restart even while gh polling is
///    suppressed.
/// 2. Hands the roots, with each root's own
///    [`SweepRegistry`](crate::sweep_registry::SweepRegistry) reachable
///    through the shared [`WorkspacePool`], to the step tick (so each step
///    spawns with `current_dir` set to its own repo root, and `.loom/locks` /
///    `.loom/logs` / `.loom/sweep-checkpoint` are correctly scoped).
/// 3. Runs one step tick with the **single global** cap, the operator's
///    `maxConcurrent` (#12406).
///
/// The cap is a single global budget shared across every workspace — never
/// replicated per repo. The token pool, read for selection and the capacity
/// advisory only, is probed once per tick from `fallback_root`; it
/// specifically is resolved via
/// [`resolve_tokens_dir_anchored`](crate::tokens_pool::paths::resolve_tokens_dir_anchored)
/// against the freshly-reloaded registry (issue #4292, trip-wire 1): when
/// `fallback_root` is not itself a recognized Loom workspace (e.g. a
/// machine-level daemon started under systemd with a bare `$HOME` cwd and no
/// `WorkingDirectory=` override), this anchors straight to the shared
/// machine-level pool rather than probing a per-repo(`fallback_root`) path
/// that can coincidentally collide with the shared default and mask a real,
/// differently-located bootstrap.
///
/// # Known limitation (documented tradeoff, deferred to phase c #3929)
///
/// The event-bus `sweep.issue.{N}.*` topics are keyed by issue number only
/// (frozen taxonomy). Two repos that each have an open issue #N publish on the
/// same topic string. This is an accepted, documented limitation for phase b;
/// the `(repo, issue)` key that disambiguates them is phase c (#3929). No new
/// topic shape is introduced here (CLAUDE.md: "New topics require a follow-up
/// issue").
#[allow(clippy::too_many_arguments)] // dynamic-cap inputs + shared state.
pub fn spawn_multi_work_finder_task(
    pool: Arc<WorkspacePool>,
    fallback_root: PathBuf,
    interval: Duration,
    configured_max: ConfiguredMax,
    health_states: Arc<WorkspaceHealthStates>,
    suppress_dispatch_during_gate: bool,
    event_bus: Arc<EventBus>,
    drain: Arc<std::sync::atomic::AtomicBool>,
    role_in_progress: crate::role_runner::InProgressGuard,
    // Reconcile-before-dispatch (Issue #6615/#7974): flips to `true` once the
    // daemon's startup claim-reconciliation pass
    // (`crate::daemon_startup_reconciliation::spawn_startup_passes`) has
    // actually finished. That pass now runs on a blocking thread rather than
    // blocking `run_daemon` itself, so this is what still guarantees no sweep
    // is admitted before a startup reclaim of a stale `loom:building` claim
    // has landed. Since #12222 the wait is bounded: see `startup_gate`.
    startup_reconciliation_ready: tokio::sync::watch::Receiver<
        crate::daemon_startup_reconciliation::StartupPasses,
    >,
) -> tokio::task::JoinHandle<()> {
    configured_max::log_loop_start(interval, configured_max);
    // #12222: about daemon start (spawned during `run_daemon` startup).
    let spawned_at = std::time::Instant::now();
    let host_id = crate::sweep_registry::host_identity();
    let process_id = crate::observability::ops::busy_slots::reporting_process_id();
    // #16434: a dedicated thread watches the tick record from outside the
    // loop's runtime and locks, so a tick that never completes is logged.
    let watch = tick_watchdog::spawn(&host_id, process_id);
    let inputs = LoopInputs {
        pool,
        fallback_root,
        interval,
        configured_max,
        health_states,
        suppress_dispatch_during_gate,
        event_bus,
        drain,
        role_in_progress,
        startup_reconciliation_ready,
        spawned_at,
        host_id,
        process_id,
        watch: Arc::clone(&watch),
        gate_passed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    // #17310: a loop task that panics is logged and respawned with fresh
    // per-loop state, after a back-off, instead of silently ending dispatch.
    tokio::spawn(supervisor::supervise(
        supervisor::Liveness::work_finder(interval),
        move |start| spawn_loop(inputs.clone(), start),
        tokio::time::sleep,
        supervisor::Backoff::default(),
        move || watch.last_tick(),
    ))
}

/// Everything one run of the work-finder loop starts from; cloned for every
/// (re)spawn by [`supervisor::supervise`] (#17310).
#[derive(Clone)]
struct LoopInputs {
    pool: Arc<WorkspacePool>,
    fallback_root: PathBuf,
    interval: Duration,
    configured_max: ConfiguredMax,
    health_states: Arc<WorkspaceHealthStates>,
    suppress_dispatch_during_gate: bool,
    event_bus: Arc<EventBus>,
    drain: Arc<std::sync::atomic::AtomicBool>,
    role_in_progress: crate::role_runner::InProgressGuard,
    startup_reconciliation_ready:
        tokio::sync::watch::Receiver<crate::daemon_startup_reconciliation::StartupPasses>,
    spawned_at: Instant,
    host_id: String,
    process_id: uuid::Uuid,
    watch: Arc<tick_watchdog::TickWatch>,
    /// Set once a loop passed the startup gate, so a respawn never waits on
    /// it again (#17310).
    gate_passed: Arc<std::sync::atomic::AtomicBool>,
}

/// Spawn one run of the work-finder loop. A [`supervisor::Start::Respawn`]
/// skips the startup jitter, and the startup gate once a run has passed it.
fn spawn_loop(inputs: LoopInputs, start: supervisor::Start) -> tokio::task::JoinHandle<()> {
    let LoopInputs {
        pool,
        fallback_root,
        interval,
        configured_max,
        health_states,
        suppress_dispatch_during_gate,
        event_bus,
        drain,
        role_in_progress,
        mut startup_reconciliation_ready,
        spawned_at,
        host_id,
        process_id,
        watch,
        gate_passed,
    } = inputs;
    tokio::spawn(async move {
        // #12073: a per-host delay before the first gather, so a fleet that
        // restarts together does not gather all at once. First run only.
        let jitter_deadline = match start {
            supervisor::Start::First => {
                crate::startup_jitter::first_run_deadline(&fallback_root, "work_finder")
            }
            supervisor::Start::Respawn => None,
        };
        // Block the loop's first REAL tick body until the startup passes
        // have finished (#6615/#7974) — but the forge-bound claim pass only
        // up to a cap (#12222): it took 20–40+ min on a host with hundreds of
        // open-PR claims. Ticking past the cap is safe; see `startup_gate`.
        // Only the first tick waits; a respawned loop (#17310) skips the gate
        // once a run has passed it. #14560: the jitter and the gate start
        // together. The first tick keeps this host's jitter offset from the
        // fleet's shared cap.
        let gate = (!gate_passed.load(std::sync::atomic::Ordering::SeqCst))
            .then(|| (&mut startup_reconciliation_ready, startup_gate::wait_cap(&fallback_root)));
        let (mut ticker, mut first_tick) =
            startup_gate::prologue(interval, jitter_deadline, gate, spawned_at).await;
        if first_tick.is_some() {
            gate_passed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // #9060: the operator ceiling is re-resolved every tick (see the
        // `configured_max` module) — no longer a frozen startup value.
        let mut configured_max_reload =
            ConfiguredMaxReloader::new(fallback_root.clone(), configured_max);
        let mut was_halted = false;
        let mut was_pressured = false;
        // #9410/#10624: the build back-off's per-repo (and optional host
        // ceiling) hysteresis states, held across ticks.
        let mut build_backoff = build_backoff::BuildBackoffs::default();
        // Pre-flight-advisory hold transition state (#5030): log the distinct
        // "held because pre-flight is broken" warning once per transition rather
        // than every tick, mirroring `was_halted`.
        let mut was_preflight_held_count: usize = 0;
        // Cap-line state (#4234): the per-tick line logs at INFO only when the
        // cap changes.
        let mut was_max_concurrent: Option<usize> = None;
        // Healthy-account transition state (#4344): logged once per change.
        let mut was_healthy_tokens: Option<usize> = None;
        // Missing-root hygiene (#4326): tracks which registered roots are
        // currently missing so `filter_missing_roots` logs a warning once per
        // transition rather than once per tick.
        let mut missing_roots_warned: HashSet<PathBuf> = HashSet::new();
        // Idle-edge role triggering (#4364): per-root idle level + per-(root,
        // role) debounce state. Fed one post-tick idle observation per root; on
        // the non-idle → idle edge it fire-and-forgets each configured on-idle
        // role. Boot state is "already idle" so an empty-queue startup never
        // fires.
        let mut idle_trigger = crate::role_runner::IdleTrigger::new();
        let mut was_rate_limited = false;
        // #17548: the step tick draws from the host's one budget, the role
        // loops' own guard, so steps and role runs share every slot.
        let mut step_driver =
            crate::step_dispatch::driver::StepDriver::new(role_in_progress.clone());
        let mut previous_published = None;
        loop {
            let wait_started = Instant::now();
            ticker.tick().await;
            // #17310: the loop reached another tick. A loop that died or
            // wedged stops beating, and `task_alive{task="work_finder"}`
            // reads 0 once its window passes.
            crate::task_liveness::beat_if_registered(crate::task_liveness::WORK_FINDER);
            let began = Instant::now();
            let (number, tick_budget) =
                crate::step_dispatch::gather_budget::begin_tick(&fallback_root);
            let _tick = watch.begin(number, tick_budget, tick_watchdog::PRE_SPAN_ALLOWANCE);
            let timing = tick_line::TickTiming {
                number,
                host_id: &host_id,
                process_id,
                began,
            };
            log::info!(
                "{}",
                timing.start_line(tick_budget, wait_started, previous_published.take())
            );

            // #8121: reload the registry and provision any newly-registered
            // root's `SweepRegistry` BEFORE the rate-limit breaker check
            // below — see `registry_refresh`'s module doc comment for
            // why this purely-local, no-GitHub-API work must never be gated
            // behind the breaker (`loom-daemon workspace add|remove
            // |set-weight` must hot-apply even while gh polling is
            // suppressed).
            let (registry, roots) = registry_refresh::refresh_local_workspace_state(
                &pool,
                &fallback_root,
                &mut missing_roots_warned,
            );

            // GitHub rate-limit circuit breaker (#4429): when the shared API
            // budget is exhausted every workspace's candidate list is a doomed
            // gh call, so skip the REST of the tick body — no listing, no
            // dispatch, no idle-edge role firing (a spawned role would hit the
            // same wall). The breaker lazily releases itself once the probed
            // reset epoch passes; the edge is logged once each way, never
            // per-tick. The registry reload + provisioning above already ran
            // unconditionally (#8121), so a workspace registered mid-
            // suppression is still hot-applied even though dispatch itself
            // stays paused.
            if let Some(rl) = crate::rate_limit_breaker::global() {
                let now = chrono::Utc::now();
                if let Some(transition) = rl.observe_tick(now) {
                    log::info!("rate_limit_breaker: {}", transition.reason);
                    crate::rate_limit_breaker::emit_transition_event(&event_bus, &transition);
                }
                if rl.skip_if_suppressed("work_finder", now) {
                    if was_rate_limited {
                        log::debug!("work_finder: tick skipped — rate-limit cooldown active");
                    } else {
                        log::info!(
                            "work_finder: tick skipped — shared GitHub API rate limit \
                             exhausted; forge polling paused until the window resets \
                             (#4429; further skips logged at DEBUG)"
                        );
                    }
                    was_rate_limited = true;
                    tick_summary::publish_rate_limit_skip(now); // #12083
                    log::info!("{}", timing.rate_limit_skip_line(now, Instant::now()));
                    continue;
                }
                was_rate_limited = false;
            }

            // The cap is the operator's setting, re-read every tick (#9060);
            // nothing else limits it (#12406).
            let max_concurrent = configured_max_reload.refresh();
            // `fallback_root` (the daemon's own seeded default) may not itself
            // be a recognized Loom workspace — e.g. a machine-level daemon
            // started under systemd with a bare `$HOME` cwd — in which case
            // `resolve_tokens_dir_anchored` (#4292) resolves straight to the
            // shared machine-level pool instead of a coincidentally-identical,
            // but empty, per-repo(`$HOME`) path.
            let tokens_dir =
                crate::tokens_pool::paths::resolve_tokens_dir_anchored(&fallback_root, &registry);
            let pool_size = token_pool_size_at_dir(&tokens_dir);
            let ranking = capacity::read_ranking_at(&tokens_dir);
            let token_limit = ranking.as_ref().map_or(pool_size, |r| r.available);
            log_healthy_token_transition(&mut was_healthy_tokens, token_limit, ranking.as_ref());
            // #11094: sample every live agent scope's `memory.peak`, folding
            // finished scopes into the repo history (`ram-scope-limit`'s `auto`
            // mode and `scope.memory` telemetry read it). Recording only since
            // #12330: RAM is no longer an admission term.
            crate::ram_peaks::sample_tick(&pool, &roots);
            // Bounded tmpfs-fraction warning (#8572, split from #8512) — logs
            // only, never gates dispatch; see `tmpfs_warning`'s module doc.
            tmpfs_warning::check_and_warn(&fallback_root);
            // Eager, out-of-cycle reclaim (#7512, #11192) for `fallback_root`,
            // due while free space is below the floor (#12406). Hygiene, not
            // admission: it never changes the cap.
            // Read the filtered CPU idle (#12114) — **observational only**
            // since #4512 (see the single-workspace loop above). It feeds the
            // `observed_idle=` figure in the axis line and `loom-daemon status`
            // / `calibrate`, which is how an operator tunes this machine's
            // `maxConcurrent`; it no longer gates admission.
            // With no published record (observability off, so no sampler tick)
            // fall back to the memoized raw sample, as before #12114.
            let (idle, phases) = tick_line::sample_pre_span(
                crate::eager_reclaim::tick(&fallback_root),
                crate::host_status::filtered_cpu_idle_fraction,
                async {
                    let _ =
                        tokio::task::spawn_blocking(crate::cpu_headroom::refresh_cpu_util_cache)
                            .await;
                    crate::cpu_headroom::cached_cpu_idle_fraction()
                },
            )
            .await;
            // The cap, for the published summary and the tick span
            // (`ops::dispatch_facts`).
            tick_summary::record_cap(crate::types::CapView {
                configured: max_concurrent,
            });
            // #12074: from here to the step tick nothing awaits, so every forge
            // read in between is bounded by the tick deadline and fails fast
            // past it; a listing does not fall through to the writer.
            let tick_deadline = std::time::Instant::now() + tick_budget;
            let read_scope = crate::gh_invocation::read_deadline::enter(tick_deadline);

            // `roots` was already resolved (registry reload + missing-root
            // filtering) by `refresh_local_workspace_state` above, before the
            // rate-limit breaker check (#8121).
            // Issue #7527: the single `token_limit` probe above reflects only
            // `fallback_root`'s resolved pool — this is the per-workspace
            // minimum across every root's OWN resolved pool, reported
            // alongside it in the tick-summary log so a shadowed repo-local
            // pool's exhaustion is visible even when the daemon's own probe
            // point looks healthy. Display-only; see
            // [`min_available_tokens_across_roots`]'s doc comment.
            let min_workspace_healthy =
                min_available_tokens_across_roots(&roots).unwrap_or(token_limit);

            // Per-repo draw weights (#11742), parallel to `pairs`: higher = drawn
            // more. The empty-registry cwd fallback resolves to the default.
            let priorities: Vec<u32> = roots.iter().map(|r| registry.weight_of(r)).collect();

            // Shard verdicts, per root, for the dispatch plan's `owning_shard`
            // only (the fleet-merge primary rule, #9288). They no longer
            // shape dispatch: the #6243 slice preference was retired (#11682)
            // because pass 2 could reject every in-slice candidate after the
            // slice had already deferred everything else. The role runner's
            // own (#6374) use of the same ring is unchanged.
            let shard_decisions = dispatch_plan::shard_decisions(&roots);

            // Per-repo main-health halt (#3930): look up each root's own gate
            // state, parallel to `pairs`. A red repo halts only its own dispatch.
            // A root whose gate *run* is in flight (#4084) is likewise held —
            // per-root, so a sibling with no gate in flight keeps dispatching
            // (the #3930 isolation contract). `suppress_dispatch_during_gate`
            // (default on) gates the in-flight term so the pre-#4084 behavior is
            // exactly recoverable.
            //
            // A scheduled drain (#4090) is daemon-global: it pauses new dispatch
            // in EVERY repo at once, so it is OR'd on top of every root's
            // per-root hold. Both terms are additive: drain holds every root
            // regardless of gate state, and a gate in flight holds its own root
            // regardless of drain state.
            let draining = drain.load(std::sync::atomic::Ordering::Relaxed);
            // #9410/#10624/#17748: in-memory reads of the debt the step tick's
            // listings recorded, one per root — no forge call; fails open when
            // unobserved.
            let build_backoff_held =
                build_backoff.step(&fallback_root, &roots, build_backoff::ledger());
            // Per-root claude-wrapper pre-flight-advisory hold (#5030): consult
            // each root's own SweepRegistry breaker. A workspace that has
            // accumulated `threshold` consecutive pre-flight deaths (broken
            // `.mcp.json`, dead token pool, ...) is held so the work-finder
            // stops burning dispatch slots on doomed ~1s deaths, EXCEPT one
            // half-open probe dispatch per cooldown to test recovery (which
            // clears the advisory automatically on success — no operator
            // action). Strictly per root: a broken workspace never holds a
            // healthy sibling (the #3930 isolation contract).
            //
            // #7708: the same slice now also carries the host-level token-pool
            // exhaustion hold — a pool with accounts but zero SPAWNABLE ones
            // (every account bad-marked or `.ranking`-hard-excluded) is
            // guaranteed to kill every sweep dispatched into it at token
            // selection, ~30s in, after the claim label flip and the lease
            // comment have already landed on a real issue. See
            // `pool_preflight::preflight_held_causes_per_root` for why the two holds
            // are computed together and why a pool hold outranks a #5030
            // recovery probe.
            let now_tick = chrono::Utc::now();
            let (preflight_held, preflight_causes, preflight_probe_roots) =
                pool_preflight::preflight_held_causes_per_root(&pool, &roots, now_tick);
            // Derive dispatch holds from the same causes recorded in the tick's rows.
            let halt_causes = halt_cause::causes_per_root(
                &health_states,
                &roots,
                suppress_dispatch_during_gate,
                &preflight_causes,
                draining,
            );
            // #11564: the result is recorded with its start for `fleet.state`.
            let halt_causes = halt_cause::publish(halt_causes, &roots);
            let halted: Vec<bool> = halt_causes.iter().map(Option::is_some).collect();
            let preflight_held_count = preflight_held.iter().filter(|&&h| h).count();
            // Distinguish a pre-flight-advisory hold from the main-health /
            // gate-in-flight holds (#5030 AC4) so an operator can tell "held
            // because pre-flight is broken" apart from "held because CI is red."
            // The slice folds four holds (#5030, #7708, write scope, #10719),
            // so this edge line counts the causes in force and defers the
            // specifics to whichever hold logged its own edge line.
            if preflight_held_count != was_preflight_held_count {
                if preflight_held_count > 0 {
                    log::warn!(
                        "work_finder: {preflight_held_count} of {} repo(s) held before dispatch \
                         ({}); see each hold's own edge line. A preflight_advisory hold (#5030) \
                         still allows one probe per cooldown; token_pool (#7708), write_scope and \
                         the workspace holds (#10719) allow none",
                        roots.len(),
                        halt_cause::held_summary(&preflight_causes)
                    );
                } else {
                    log::info!(
                        "work_finder: pre-dispatch holds cleared for all repos — dispatch \
                         resuming (#5030/#7708/#10719)"
                    );
                }
                was_preflight_held_count = preflight_held_count;
            }
            for probe_root in &preflight_probe_roots {
                log::info!(
                    "work_finder: pre-flight advisory recovery probe — allowing one dispatch to \
                     {} to test recovery (#5030)",
                    probe_root.display()
                );
            }
            let any_halted = halted.iter().any(|&h| h);
            // #9244 red-main-fix lanes, parallel to `roots`: which halted repos
            // are verified red with no other hold (they admit their fixes).
            let lanes = main_red_fix::lanes_per_root(
                &health_states,
                &roots,
                suppress_dispatch_during_gate,
                &preflight_held,
                draining,
            );

            let axis_line = format!(
                "work_finder: cap = {max_concurrent} (maxConcurrent, #12406; \
                 pool={pool_size}, healthy_tokens={token_limit} [selection only], \
                 any_halted={any_halted}, preflight_held={preflight_held_count}, \
                 build_backoff_held={build_backoff_held} (#9410), \
                 observed_idle={}, workspaces={}, priorities={priorities:?})",
                format_idle(idle),
                roots.len()
            );
            if was_max_concurrent != Some(max_concurrent) {
                log::info!("{axis_line}");
                was_max_concurrent = Some(max_concurrent);
            } else {
                log::debug!("{axis_line}");
            }

            let span_started = Instant::now();
            let tick_started = chrono::Utc::now();
            // #12256: the tick's forge calls are children of its span.
            let tick_parent = crate::gh_invocation::telemetry::enter_parent(Some(
                crate::observability::ops::dispatch::tick_context(tick_started),
            ));
            // #11909: the step tick is the only item dispatch path.
            // Capture the listing before the draws. The publisher coalesces a
            // same-minute completion while slow draws can export both samples.
            let pending_listing = std::sync::OnceLock::new();
            let report = step_driver.tick(&crate::step_dispatch::driver::TickInputs {
                pool: &pool,
                roots: &roots,
                weights: &priorities,
                halted: &halted,
                halt_causes: &halt_causes,
                lanes: &lanes,
                build_backoff: &build_backoff_held.per_workspace,
                max_concurrent,
                deadline: Some(tick_deadline),
                gather_concurrency: crate::step_dispatch::gather_budget::gather_concurrency(
                    &fallback_root,
                ),
                spawn_concurrency: crate::step_dispatch::gather_budget::spawn_concurrency(
                    &fallback_root,
                ),
                discovery: crate::discovery::Chain::for_root(&fallback_root),
                on_listed: Some(&|listed| {
                    if let Some(pending) = PendingListedQueue::start(listed, chrono::Utc::now()) {
                        let _ = pending_listing.set(pending);
                    }
                }),
            });
            let listed_at = pending_listing
                .into_inner()
                .and_then(PendingListedQueue::finish);
            drop(tick_parent);
            drop(read_scope);

            // Publish before any logging so `loom-daemon health` sees the same
            // tick the log line describes (#4761).
            let plan = dispatch_plan::PlanInputs::new(max_concurrent, interval, &shard_decisions);
            // #17560: the burst this tick ran under, read once at completion
            // for the published summary and the tick line alike, against the
            // daemon's own workspace. A snapshot: a burst that ends after this
            // leaves the summary as it was until the next tick completes.
            let burst = crate::fleet_burst::overlay::view_for(&fallback_root);
            let (completed_at, span_completed) = publish_tick(
                &report,
                max_concurrent,
                tick_started,
                &roots,
                Some(&plan),
                burst.clone(),
            );
            let published = Instant::now();
            previous_published = Some(published);
            log::info!(
                "{}",
                timing.completion_line(&tick_line::Completion {
                    started_at: tick_started,
                    completed_at,
                    span_started,
                    span_completed,
                    published,
                    phases,
                    listed: listed_at,
                })
            );

            if report.halted && !was_halted {
                // #9591: name the hold(s) actually active — a drain is not a red main.
                let flags = (suppress_dispatch_during_gate, draining);
                let t = halt_log::tally(&halted, &health_states, &roots, &preflight_held, flags);
                log::warn!("{}", t.warn_line());
            } else if !report.halted && was_halted {
                log::info!("work_finder: dispatch hold cleared — resuming dispatch");
            }
            was_halted = report.halted;

            let tick_line = tick_line::TickLine {
                max_concurrent,
                pool_size,
                token_limit,
                min_workspace_healthy,
                workspaces: roots.len(),
                burst,
            };
            tick_line::log(&report, &tick_line);
            // #10624: which repos the build back-off deferred (INFO on change).
            build_backoff.log_deferred(&report.queue, &roots);

            // #11857: a partial hold (say one maintain-only repo) must not
            // silence the capacity advisory for the healthy repos beside it.
            if !report.halted_fully() {
                // #5305: `token_bound` is a pure starvation check.
                let assessment = capacity::assess_pressure(
                    ranking.as_ref(),
                    pool_size,
                    token_limit,
                    report.deferred_capacity,
                    capacity::DEFAULT_ADVISORY_MIN_QUEUED,
                );
                was_pressured = emit_capacity_transition(&event_bus, was_pressured, &assessment);
            }

            // Idle-edge role triggering (#4364). A dispatch this tick registers
            // in that root's registry immediately, so a **post-tick** per-root
            // `in_flight().is_empty()` already encodes both halves of "idle":
            // nothing running AND nothing dispatched this tick. `observe_edge`
            // then converts that level into the non-idle → idle EDGE; on the
            // edge, `observe_and_fire_idle` fire-and-forgets each configured
            // on-idle role (never awaited here — the tick must not block on a
            // multi-minute role session). `draining` (#4090) suppresses firing;
            // per-root config gating (enabled + `onIdle`) is applied inside.
            for root in &roots {
                let idle_now = pool.get_or_provision(root).lock().map_or(true, |mut reg| {
                    reg.reap_liveness();
                    reg.occupied_issues().is_empty()
                });
                crate::role_runner::observe_and_fire_idle(
                    &mut idle_trigger,
                    &role_in_progress,
                    root,
                    idle_now,
                    draining,
                );
            }
            // #12222: time from daemon start to the first completed tick.
            if let Some(first_tick) = first_tick.as_mut() {
                first_tick.completed(&event_bus);
            }
        }
    })
}

/// Render the measured CPU idle fraction for the per-tick axis line as a
/// percentage, or `"n/a"` when no sample exists yet (#4512).
///
/// This figure is **observational**: it is the evidence an operator uses to
/// decide whether this machine's `maxConcurrent` is too low (host sits idle) or
/// too high (host is saturated).
fn format_idle(idle: Option<f64>) -> String {
    idle.map_or_else(|| "n/a".to_string(), |f| format!("{:.0}%", f * 100.0))
}

/// Log the count of healthy (`available`) token accounts once, on a **state
/// change** — never every tick (#4344 AC).
///
/// `prev` is the last logged healthy count (carried across ticks); it is
/// updated in place. The very first observation seeds `prev` silently (no
/// startup line); every subsequent change logs a single `info!` edge naming the
/// old → new healthy count and the ranking total, so an operator can see the
/// token axis move — an account batch resetting, or the pool going
/// token-starved (`… -> 0 …`) — without a steady-state stream. Mirrors the
/// state-change-dedup discipline the cap line (`was_max_concurrent`) and the
/// capacity advisory (`was_pressured`) already use.
/// Minimum "available" (healthy) token count across every registered
/// workspace's **own** resolved pool (issue #7527) — as opposed to the
/// `token_limit` computed once per multi-workspace tick from a single probe
/// of `fallback_root`'s resolved pool ([`spawn_multi_work_finder_task`]'s
/// doc comment), which is then reused unchanged as the `healthy=` figure a
/// tick's log line reports for every workspace it dispatches to.
///
/// The two can diverge: a registered workspace with its own repo-local
/// `.loom/tokens/` pool (#3938 per-repo-then-shared precedence) can be fully
/// exhausted while `fallback_root`'s resolved pool (frequently the shared
/// machine-level pool, since the daemon's own working directory rarely
/// carries a repo-local pool) is healthy. That is exactly the incident
/// behind #7527: an operator readmitted the shared pool, the tick log's
/// `healthy=` figure looked fine, and sweeps in the shadowed repo-local
/// pools kept insta-crashing on account exhaustion regardless — nothing in
/// the log named the divergence.
///
/// This is a **display-only** figure. It is never wired into
/// the cap or [`capacity::assess_pressure`] —
/// both keep consuming the original single-probe `token_limit`/`ranking`
/// unchanged — so this does not reintroduce the token-count capacity gating
/// #5270 removed; it only makes the log line honest about what `healthy=`
/// does and does not cover.
///
/// Returns `None` when `roots` is empty (nothing to take a minimum over), so
/// the caller can fall back to `token_limit` itself rather than a synthetic
/// zero.
fn min_available_tokens_across_roots(roots: &[PathBuf]) -> Option<usize> {
    roots
        .iter()
        .map(|root| {
            let dir = crate::tokens_pool::paths::resolve_tokens_dir(root);
            let pool_size = token_pool_size_at_dir(&dir);
            capacity::read_ranking_at(&dir).map_or(pool_size, |r| r.available)
        })
        .min()
}

fn log_healthy_token_transition(
    prev: &mut Option<usize>,
    healthy: usize,
    ranking: Option<&capacity::RankingSnapshot>,
) {
    if *prev == Some(healthy) {
        return;
    }
    if let Some(old) = *prev {
        let total = ranking
            .map_or_else(|| "n/a (no ranking; raw pool)".to_string(), |r| r.total.to_string());
        if healthy == 0 {
            log::warn!(
                "work_finder: healthy token accounts {old} -> 0 (of {total}) — dispatch is \
                 token-starved until an account resets or is added (`loom-daemon tokens check --ranking`)"
            );
        } else {
            log::info!(
                "work_finder: healthy token accounts {old} -> {healthy} (of {total}) — \
                 dynamic-cap token axis follows"
            );
        }
    }
    *prev = Some(healthy);
}

/// Emit the add-capacity advisory / recovery on a token-pressure **state
/// change** and return the new pressured state. A no-op (returns `was_pressured`
/// unchanged) when the state is stable, so the operator sees one advisory on the
/// way in and one recovery on the way out — never a per-tick stream (#3902).
///
/// Each transition is surfaced on all three operator channels required by the
/// issue: the daemon log, the `daemon.capacity.advisory` event-bus topic, and —
/// via the recomputed [`crate::types::CapacityReport`] — the daemon status view.
fn emit_capacity_transition(
    event_bus: &Arc<EventBus>,
    was_pressured: bool,
    assessment: &capacity::PressureAssessment,
) -> bool {
    if assessment.pressured && !was_pressured {
        let advisory = CapacityAdvisory::pressure(assessment);
        log::warn!("work_finder: {}", advisory.message);
        publish_capacity_advisory(event_bus, &advisory);
        true
    } else if !assessment.pressured && was_pressured {
        let advisory = CapacityAdvisory::recovery(assessment);
        log::info!("work_finder: {}", advisory.message);
        publish_capacity_advisory(event_bus, &advisory);
        false
    } else {
        was_pressured
    }
}

/// Publish a [`CapacityAdvisory`] on the `daemon.capacity.advisory` topic.
/// Fire-and-forget: a `NoSubscribers` result is logged at debug and ignored
/// (matching the daemon's other publish sites).
fn publish_capacity_advisory(event_bus: &Arc<EventBus>, advisory: &CapacityAdvisory) {
    let event = Event::CapacityAdvisory {
        pressured: advisory.pressured,
        queued: advisory.queued,
        healthy_accounts: advisory.healthy_accounts,
        exhausted_accounts: advisory.exhausted_accounts,
        total_accounts: advisory.total_accounts,
        estimated_drain_minutes: advisory.estimated_drain_minutes,
        message: advisory.message.clone(),
    };
    if let Err(e) = event_bus.publish(event) {
        log::debug!("work_finder: capacity advisory not delivered: {e}");
    }
}

// ============================================================================
// Concrete runtime adapters (forge-backed source + registry dispatcher)
// ============================================================================

/// Concrete [`WorkSource`] / [`WorkDispatcher`] implementations that wire the
/// finder to the live forge (`gh`) and the daemon's [`SweepRegistry`]. Lives in
/// its own file (#8572), like [`registry_refresh`]; the move was pure, with no
/// behavior change.
pub mod forge;

// Re-export the concrete adapters at the module root for ergonomic wiring.
pub use forge::{GhWorkSource, RegistryDispatcher};

pub mod pool_preflight;

// Purely-local registry reload + workspace provisioning for the tick loop
// (#8121). Lives in its own file.
mod registry_refresh;

/// The bounded, non-spammy tmpfs-fraction warning (issue #8572, split from
/// #8512) — logs, never gates dispatch. Lives in its own file.
mod tmpfs_warning;

/// Cause-attributed wording for the "dispatch halted" transition line (#9591).
/// Lives in its own file.
mod halt_log;

/// Per-tick hot-reload of the operator ceiling `configured_max` (#9060). Its
/// own file.
pub mod configured_max;
pub use configured_max::{ConfiguredMax, ConfiguredMaxReloader};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
