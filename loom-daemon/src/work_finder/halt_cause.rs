//! Closed hold-cause vocabulary for a held workspace (Issue #9017).
//!
//! The work finder's loop folds several independent per-root and daemon-global
//! hold signals into one `halted: &[bool]`, which on its own can say only
//! "repo dispatch held" — never whether by a red main, a gate run, the token
//! pool or a drain. This seam module owns the named-cause counterpart: a
//! small closed vocabulary plus the per-root fold that computes it. The step
//! tick records the causes on its report ([`super::TickReport::note_halts`])
//! and the loop publishes them for `fleet.state`; the tick's own result
//! reads them (`observability::ops::dispatch::halted_result`). It lives in
//! its own file, as `tick_report.rs` and `pool_preflight.rs` were split out
//! of `work_finder.rs`.
//!
//! The bool fold stays authoritative for *routing* (a root is held or it is
//! not); the cause is the *attribution* layered on top. Deriving the bool as
//! `cause.is_some()` keeps the two in lockstep by construction.
//!
//! `token_pool` and `preflight_advisory` are deliberately distinct values:
//! [`crate::work_finder::pool_preflight::preflight_held_causes_per_root`]
//! folds the #7708 token-pool exhaustion hold and the #5030 claude-wrapper
//! pre-flight advisory into one pass and splits them back out — an
//! operator's remedy for a dead pool (add/wait for accounts) is different
//! from a broken `.mcp.json` (fix the workspace).

use std::path::PathBuf;

pub mod since;
pub use since::publish;

use crate::main_health_gate::WorkspaceHealthStates;

/// Why one workspace's dispatch is held this tick. A closed vocabulary: the
/// `detail` a `workspace_halted` row carries on public views is one of these
/// tokens verbatim, so no free-form text ever reaches the wire from this
/// path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HaltCause {
    /// The root's `main` is verified-red (`is_halted`, #3930).
    MainRed,
    /// A build-gate run against the root is in flight and the
    /// `suppress_dispatch_during_gate` knob is on (#4084).
    GatePending,
    /// The resolved token pool has no spawnable accounts (#7708), or a peer
    /// host reported the same pool unspawnable (#8001).
    TokenPool,
    /// The root's claude-wrapper pre-flight advisory is tripped (broken
    /// `.mcp.json`, repeated crash deaths — #5030).
    PreflightAdvisory,
    /// A daemon-global scheduled drain is in progress (#4090).
    Drain,
    /// This installation may not write to the root's repository (#9548):
    /// `gh` resolves it to an `upstream` rather than origin, it is not
    /// managed here, or the credential lacks WRITE.
    WriteScope,
    /// The root's installed Loom is too old for this daemon or the fleet
    /// floor and differs from the payload (W3, #10719). Clears on a resync.
    InstallIncompatible,
    /// The root's installed Loom needs a newer daemon than this one (W4,
    /// #10719). Clears when this host has rolled.
    DaemonTooOld,
    /// The registry marks the root maintain-only (#11186): the daemon keeps
    /// its Loom install current and never dispatches into it. An operator's
    /// choice; it clears only when the mark is lifted.
    MaintainOnly,
    /// The root's draw weight is 0 (#11742): it is never drawn, so its ready
    /// issues wait. An operator's choice; clears when the weight is raised.
    WeightZero,
    /// The root's checkout is a linked install whose link root, or the
    /// version directory a committed link points at, is missing on this host
    /// (#16408). Clears on the first workspace pass after the path exists.
    LinkRootMissing,
    /// A volume the daemon writes to is below the disk admission floor
    /// (#18036, [`crate::disk_floor`]). Daemon-global, and it outranks every
    /// per-root cause: no probe or red-main fix lane passes it. Clears once
    /// free space is back above the floor plus its hysteresis.
    DiskFloor,
}

impl HaltCause {
    /// Every halt cause, in [`Self::as_str`] wire-token order.
    pub const ALL: [Self; 12] = [
        Self::MainRed,
        Self::GatePending,
        Self::TokenPool,
        Self::PreflightAdvisory,
        Self::Drain,
        Self::WriteScope,
        Self::InstallIncompatible,
        Self::DaemonTooOld,
        Self::MaintainOnly,
        Self::WeightZero,
        Self::LinkRootMissing,
        Self::DiskFloor,
    ];

    /// The cause whose [`Self::as_str`] is `raw`, or `None` when `raw` is not
    /// in the closed vocabulary. The validation half of the disposition-span
    /// exporter's (#9673) structured-extraction rule: a `workspace_halted`
    /// row's `detail` may reach a span attribute only through here, so no
    /// free-form text ever does.
    #[must_use]
    pub fn from_wire(raw: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|cause| cause.as_str() == raw)
    }

    /// The wire token carried in a `workspace_halted` row's `detail`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MainRed => "main_red",
            Self::GatePending => "gate_pending",
            Self::TokenPool => "token_pool",
            Self::PreflightAdvisory => "preflight_advisory",
            Self::Drain => "drain",
            Self::WriteScope => "write_scope",
            Self::InstallIncompatible => "install_incompatible",
            Self::DaemonTooOld => "daemon_too_old",
            Self::MaintainOnly => "maintain_only",
            Self::WeightZero => "weight_zero",
            Self::LinkRootMissing => "link_root_missing",
            Self::DiskFloor => "disk_floor",
        }
    }
}

/// `2 token_pool, 1 daemon_too_old`: how many roots each cause holds, in
/// [`HaltCause::ALL`] order, for the work finder's pre-dispatch hold line.
/// That slice folds four holds (pre-flight advisory, token pool, write scope
/// and the #10719 workspace hold), so the line names the ones in force
/// instead of guessing.
#[must_use]
pub fn held_summary(causes: &[Option<HaltCause>]) -> String {
    let parts: Vec<String> = HaltCause::ALL
        .iter()
        .filter_map(|cause| {
            let n = causes.iter().filter(|c| **c == Some(*cause)).count();
            (n > 0).then(|| format!("{n} {}", cause.as_str()))
        })
        .collect();
    parts.join(", ")
}

/// Hold every root as [`HaltCause::DiskFloor`] while the disk admission floor
/// is engaged (#18036), over any per-root cause: it is the one in force on all
/// of them. Applied to [`causes_per_root`]'s result.
#[must_use]
pub fn apply_disk_floor(causes: Vec<Option<HaltCause>>, held: bool) -> Vec<Option<HaltCause>> {
    if held {
        vec![Some(HaltCause::DiskFloor); causes.len()]
    } else {
        causes
    }
}

/// Determine why each root is held using its health, gate and pre-flight state
/// and the daemon-wide drain flag (#9017).
///
/// `preflight_causes` is parallel to `roots`, as computed by
/// [`crate::work_finder::pool_preflight::preflight_held_causes_per_root`];
/// a missing entry defaults to *not held*.
///
/// **Precedence** — when several causes are true at once for the same root,
/// the first of these wins, so the row always names one cause:
///
/// 1. `main_red` — the most root-specific, operator-actionable cause; a red
///    `main` is why the queue usually looks at this row at all.
/// 2. `gate_pending` — transient and per-root; it clears on its own when the
///    gate run finishes.
/// 3. `token_pool` — per-root (or pool-shared); outranks the advisory below
///    because a pool hold allows no recovery probe, mirroring the existing
///    "a pool hold outranks a #5030 recovery probe" rule.
/// 4. `preflight_advisory` — per-root, and already probe-driven, so it is the
///    least urgent of the per-root holds.
/// 5. `drain` — daemon-global operator intent.
///
/// `None` means the root is not held. `cause.is_some()` is byte-for-byte the
/// bool fold's `true`, which is how the production loop derives its `halted`
/// slice from this function — one source of truth, so the slice the tick
/// routes on and the causes its rows record can never disagree.
#[must_use]
pub fn causes_per_root(
    health_states: &WorkspaceHealthStates,
    roots: &[PathBuf],
    suppress_dispatch_during_gate: bool,
    preflight_causes: &[Option<HaltCause>],
    draining: bool,
) -> Vec<Option<HaltCause>> {
    roots
        .iter()
        .enumerate()
        .map(|(i, root)| {
            if health_states.is_halted(root) {
                return Some(HaltCause::MainRed);
            }
            if suppress_dispatch_during_gate && health_states.is_gate_in_flight(root) {
                return Some(HaltCause::GatePending);
            }
            if let Some(cause) = preflight_causes.get(i).copied().flatten() {
                return Some(cause);
            }
            draining.then_some(HaltCause::Drain)
        })
        .collect()
}

#[cfg(test)]
#[path = "halt_cause_tests.rs"]
mod tests;
