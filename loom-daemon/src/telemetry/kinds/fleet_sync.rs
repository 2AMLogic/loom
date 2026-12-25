//! `loom.fleet.sync` (#17854): one record per fleet-sync pass, so a failed
//! fleet-store read is queryable from the telemetry backend even when it made
//! no forge call.
//!
//! # Why this kind exists
//!
//! The daemon's fleet-store reads used to be visible only as the forge calls
//! they made (`invoke github` spans with `github.operation = fleet_store`). A
//! pass that failed before or after that call — a reader credential that could
//! not be set up, a roster that did not parse — left a `daemon.log` line, an
//! event-bus record and, after several failing passes, a `fleet.sync-error`
//! alert, but nothing in SigNoz. "Did this host fail to read the store, and
//! why?" had no query.
//!
//! `fleet_sync::report` emits exactly one record per pass (startup and timer)
//! through [`crate::observability::ops`], carrying the outcome, a closed-set
//! reason, whether the store was served from the cache, and the store and
//! commit the pass read.
//!
//! # Wire safety
//!
//! The pass's errors are free-form `anyhow` strings that can carry local
//! paths and `gh` stderr. None of that text reaches the record: `reason` is a
//! [`FleetSyncReason`] the emitter classifies the text into, and the record
//! holds no error string, no store file content and no path. The store's
//! commit rides as the `loom.fleet.store.commit` **attribute** on this record
//! only — never as a `vcs.*` resource slot, which describes the daemon's own
//! build, not the store it reads.
//!
//! **OTLP only.** The scalars ride as `loom.fleet.sync.*` / `loom.fleet.store.*`
//! attributes ([`FLEET_SYNC_LOG_ATTRIBUTE_KEYS`], which the collector's log
//! `keep_keys` must list; contract-tested). The body is the record's JSON.
//! **Provenance is required.**

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::telemetry::provenance::Provenance;

/// Every log attribute key this kind exports besides `loom.kind` and
/// `loom.record_id` (already kept). The collector's `transform/privacy` log
/// `keep_keys` must list each.
pub const FLEET_SYNC_LOG_ATTRIBUTE_KEYS: &[&str] = &[
    "loom.fleet.sync.outcome",
    "loom.fleet.sync.reason",
    "loom.fleet.sync.stage",
    "loom.fleet.sync.pass",
    "loom.fleet.sync.cached",
    "loom.fleet.store.repo",
    "loom.fleet.store.commit",
    "loom.fleet.sync.version",
    "loom.fleet.sync.revision",
    "loom.fleet.sync.provenance_complete",
];

/// How a pass ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FleetSyncOutcome {
    /// Every half of the pass completed. A pass served from the cache is `ok`
    /// too: the host still runs the store's config, from the last commit the
    /// forge confirmed — `cached` and `reason` say so.
    Ok,
    /// A half of the pass recorded an error, or the pass did not finish.
    Error,
}

impl FleetSyncOutcome {
    /// The wire spelling (also the attribute value).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }
}

/// Which half of the pass a reason describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetSyncStage {
    /// The config tiers.
    Config,
    /// The roster.
    Roster,
    /// The fleet version floor.
    Floor,
    /// The per-repo fleet tier.
    RepoConfig,
    /// The pass as a whole (it panicked, or did not finish within its cap).
    Pass,
}

impl FleetSyncStage {
    /// The wire spelling (also the attribute value).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Roster => "roster",
            Self::Floor => "floor",
            Self::RepoConfig => "repo_config",
            Self::Pass => "pass",
        }
    }
}

/// Why a pass is degraded: a closed set, so free text stays out of attributes.
///
/// On an `error` record it is the class of the first half that errored; on an
/// `ok` record it is present only when the store was served from the cache,
/// and names why the forge did not confirm the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FleetSyncReason {
    /// No reader can serve the store, and minting a bootstrap reader failed:
    /// the reader setup itself needs fixing (`fleet_store::gh`).
    ReaderBootstrapFailed,
    /// The read was shed: no reader can serve the store.
    ReaderUnavailable,
    /// The forge could not be reached: `gh` did not run, or gave no HTTP
    /// response.
    ForgeUnreachable,
    /// The forge answered an error status.
    ForgeRefused,
    /// Fetched content was rejected: the snapshot, tree, blob, roster or
    /// compiled fleet document did not parse, or a contract file is missing.
    ContentRejected,
    /// This host's id names no store host.
    HostNotInStore,
    /// `loom_min_version` is malformed; the last good floor is kept.
    FloorMalformed,
    /// A rendered tier or registry change could not be written.
    WriteFailed,
    /// A render was refused because it would drop top-level blocks the file on
    /// disk carries.
    LossyRenderRefused,
    /// The machine tier is disabled (the private-defaults env is empty).
    MachineTierDisabled,
    /// The workspace registry could not be resolved or read.
    RegistryUnreadable,
    /// The pass panicked.
    PassPanicked,
    /// The startup pass did not finish within its cap.
    StartupTimeout,
    /// An error the classifier does not recognise.
    Other,
}

impl FleetSyncReason {
    /// The wire spelling (also the attribute value).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReaderBootstrapFailed => "reader-bootstrap-failed",
            Self::ReaderUnavailable => "reader-unavailable",
            Self::ForgeUnreachable => "forge-unreachable",
            Self::ForgeRefused => "forge-refused",
            Self::ContentRejected => "content-rejected",
            Self::HostNotInStore => "host-not-in-store",
            Self::FloorMalformed => "floor-malformed",
            Self::WriteFailed => "write-failed",
            Self::LossyRenderRefused => "lossy-render-refused",
            Self::MachineTierDisabled => "machine-tier-disabled",
            Self::RegistryUnreadable => "registry-unreadable",
            Self::PassPanicked => "pass-panicked",
            Self::StartupTimeout => "startup-timeout",
            Self::Other => "other",
        }
    }
}

/// The `loom.fleet.sync` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetSyncRecord {
    /// `startup` or `timer`.
    pub pass: String,
    /// How the pass ended.
    pub outcome: FleetSyncOutcome,
    /// Why the pass is degraded; absent on a clean live pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<FleetSyncReason>,
    /// Which half of the pass [`Self::reason`] describes; present exactly when
    /// the reason is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<FleetSyncStage>,
    /// The snapshot came from the cache rather than the forge.
    pub cached: bool,
    /// The store, `OWNER/REPO`.
    pub store_repo: String,
    /// The store commit the pass read; absent when none was read (never a
    /// placeholder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The host that ran the pass.
    pub host: String,
    /// When the pass ran.
    pub at: DateTime<Utc>,
    /// The observing build.
    pub loom: Provenance,
}

impl FleetSyncRecord {
    /// Whether the record carries valid provenance.
    #[must_use]
    pub fn has_provenance(&self) -> bool {
        self.loom.is_valid()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_and_stage_has_a_distinct_wire_name() {
        let reasons = [
            FleetSyncReason::ReaderBootstrapFailed,
            FleetSyncReason::ReaderUnavailable,
            FleetSyncReason::ForgeUnreachable,
            FleetSyncReason::ForgeRefused,
            FleetSyncReason::ContentRejected,
            FleetSyncReason::HostNotInStore,
            FleetSyncReason::FloorMalformed,
            FleetSyncReason::WriteFailed,
            FleetSyncReason::LossyRenderRefused,
            FleetSyncReason::MachineTierDisabled,
            FleetSyncReason::RegistryUnreadable,
            FleetSyncReason::PassPanicked,
            FleetSyncReason::StartupTimeout,
            FleetSyncReason::Other,
        ];
        let mut names: Vec<&str> = reasons.iter().map(|r| r.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), reasons.len(), "reason wire names are unique");
        for r in reasons {
            let json = serde_json::to_string(&r).unwrap();
            assert_eq!(json, format!("\"{}\"", r.as_str()), "{r:?}");
        }
        for (stage, name) in [
            (FleetSyncStage::Config, "config"),
            (FleetSyncStage::Roster, "roster"),
            (FleetSyncStage::Floor, "floor"),
            (FleetSyncStage::RepoConfig, "repo_config"),
            (FleetSyncStage::Pass, "pass"),
        ] {
            assert_eq!(serde_json::to_string(&stage).unwrap(), format!("\"{name}\""));
        }
        assert_eq!(serde_json::to_string(&FleetSyncOutcome::Ok).unwrap(), "\"ok\"");
        assert_eq!(serde_json::to_string(&FleetSyncOutcome::Error).unwrap(), "\"error\"");
    }
}
