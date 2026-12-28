//! `loom.fleet.sync` emission (#17854): one record per fleet-sync pass, so a
//! failed fleet-store read is queryable from the telemetry backend even when
//! it made no forge call.
//!
//! [`emit_pass`] is called from [`super::report`], the one place the startup
//! and the timer pass both go through once their snapshot is published, so a
//! finished pass yields exactly one record whatever its halves found. A pass
//! that never gets there — it panicked, or the startup pass blew its
//! wall-clock cap — is recorded by [`emit_unfinished`] from the arm that
//! observes that, so it is not silent either.
//!
//! # Why the startup record is held
//!
//! `observability::ops::emit_record` is a no-op until
//! [`crate::observability::spawn_task`] registers the process-global sink, and
//! that runs with the observers in `run_daemon`, long after
//! [`super::start`] has run the startup pass and its `report`. The startup
//! record would be lost exactly when it matters (a boot-time reader failure).
//! So until [`release_held`] is called — from `run_daemon`, right before
//! `alerts::start`, for the same reason — a record that finds no sink waits in
//! a bounded hold. `release_held` hands everything held to the sink the
//! observers just registered, or drops it when observability is off. After
//! that the sink is settled for the process and records go straight to
//! `emit_record`. The one case it cannot cover is a `stopped` host, which
//! exits inside [`super::start`] before any observer exists.
//!
//! # Reasons are classified, never copied
//!
//! The pass's errors are free-form `anyhow` text that can carry local paths
//! and `gh` stderr, so none of it is exported: [`classify`] maps the text to
//! the closed [`FleetSyncReason`] set by the literal wording `fleet_store` and
//! this module produce, and the record carries that and nothing else of the
//! error. The same classifier names the fetch failure behind a cached
//! snapshot ([`super::config_pass`] keeps the class, never the text).
//!
//! # Best effort
//!
//! Nothing here can fail or panic the pass: the record is built from the
//! snapshot by value, the hold is a poison-tolerant mutex, and the ops queue's
//! offer is infallible. With no OTLP exporter every path here is a no-op.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};

use super::{FleetSyncStatus, PassInputs};
pub use crate::telemetry::kinds::fleet_sync::FleetSyncReason;
use crate::telemetry::kinds::fleet_sync::{FleetSyncOutcome, FleetSyncRecord, FleetSyncStage};
use crate::telemetry::provenance::Provenance;
use crate::telemetry::TelemetryRecord;

/// Records held before the ops sink exists; past this a further one is
/// dropped, and the startup record (the oldest) is kept.
pub const HOLD_CAPACITY: usize = 8;

/// The halves of a pass whose error [`FleetSyncStatus::errored`] counts, in
/// the order a record names them: a failed fetch with no cache errors the
/// config half first and the floor last, so the first entry carries the cause.
const ERRORED_HALVES: [FleetSyncStage; 4] = [
    FleetSyncStage::Config,
    FleetSyncStage::Roster,
    FleetSyncStage::RepoConfig,
    FleetSyncStage::Floor,
];

/// Map a pass error to the closed reason set. Checked in order: the first
/// wording that matches wins, and [`FleetSyncReason::Other`] when none does.
#[must_use]
pub fn classify(error: &str) -> FleetSyncReason {
    /// Fetched content the parser refused, by the wording `fleet_store`
    /// produces for it.
    const CONTENT: &[&str] = &[
        "for a commit SHA",
        "malformed tree response",
        "malformed blob response",
        "malformed blob SHA",
        "unexpected blob encoding",
        "blob content is not valid base64",
        "tree listing was truncated",
        "the store has no ",
        "parsing store file ",
        "is not a JSON object",
        "not valid JSON",
        "top level must be a JSON object",
        "not a compiled fleet document",
        "is not a valid roster",
        "`root` must be",
        "`repos` must be",
        "`repos[",
        "`state` must be",
        "`config` must be",
        "`config.defaults` must be",
        "`config.hosts",
        "`_generated.schema_version` is",
    ];
    if error.contains("minting a bootstrap reader failed") {
        return FleetSyncReason::ReaderBootstrapFailed;
    }
    if error.contains("was shed") {
        return FleetSyncReason::ReaderUnavailable;
    }
    if error.contains("is not in the store") {
        return FleetSyncReason::HostNotInStore;
    }
    if error.contains("malformed `loom_min_version`") {
        return FleetSyncReason::FloorMalformed;
    }
    if error.contains("would DROP top-level block") {
        return FleetSyncReason::LossyRenderRefused;
    }
    if error.contains("the machine tier is disabled") {
        return FleetSyncReason::MachineTierDisabled;
    }
    if error.contains("forge answered HTTP") {
        return FleetSyncReason::ForgeRefused;
    }
    if error.contains("workspace registry") || error.contains("no home directory") {
        return FleetSyncReason::RegistryUnreadable;
    }
    if CONTENT.iter().any(|m| error.contains(m)) {
        return FleetSyncReason::ContentRejected;
    }
    if error.contains("could not reach the forge")
        || error.contains("failed before an HTTP response")
        || error.contains("failed to invoke")
    {
        return FleetSyncReason::ForgeUnreachable;
    }
    // A rendered tier (`writing <path>`), a per-repo fleet tier, or a roster
    // change (`roster::describe`'s `+ add` / `- remove` / `~ weight` lines).
    if error.starts_with("writing ")
        || error.contains("per-repo fleet tier for ")
        || ["+ ", "- ", "~ "].iter().any(|p| error.starts_with(p))
    {
        return FleetSyncReason::WriteFailed;
    }
    FleetSyncReason::Other
}

/// What degrades a finished pass: the first errored half, else the fetch
/// failure a cached snapshot stands in for, else nothing.
fn degradation(
    status: &FleetSyncStatus,
) -> (FleetSyncOutcome, Option<FleetSyncReason>, Option<FleetSyncStage>) {
    let errors = [
        status.config.error.as_deref(),
        status.roster.error.as_deref(),
        status.repo_config.error.as_deref(),
        status.floor.error.as_deref(),
    ];
    for (stage, error) in ERRORED_HALVES.iter().zip(errors) {
        if let Some(error) = error {
            return (FleetSyncOutcome::Error, Some(classify(error)), Some(*stage));
        }
    }
    if status.config.cached {
        return (
            FleetSyncOutcome::Ok,
            Some(
                status
                    .config
                    .cached_reason
                    .unwrap_or(FleetSyncReason::Other),
            ),
            Some(FleetSyncStage::Config),
        );
    }
    (FleetSyncOutcome::Ok, None, None)
}

/// The record for a finished pass, or `None` when the build's provenance does
/// not validate (the record is then not exported, like every provenance-bearing
/// kind).
#[must_use]
pub fn record_for(status: &FleetSyncStatus) -> Option<FleetSyncRecord> {
    let loom = Provenance::current();
    if !loom.is_valid() {
        return None;
    }
    let (outcome, reason, stage) = degradation(status);
    Some(FleetSyncRecord {
        pass: status.pass.clone(),
        outcome,
        reason,
        stage,
        cached: status.config.cached,
        store_repo: status.repo.clone(),
        commit: status.config.commit.clone(),
        host: status.host.clone(),
        at: status.at,
        loom,
    })
}

/// Record one finished pass: exactly one `loom.fleet.sync` record.
pub(super) fn emit_pass(status: &FleetSyncStatus) {
    let Some(record) = record_for(status) else {
        return;
    };
    offer(record);
}

/// Record a pass that did not finish, so it is not silent: `reason` is
/// [`FleetSyncReason::PassPanicked`] or
/// [`FleetSyncReason::StartupTimeout`], `at` is when the pass started. No
/// snapshot came out of it, so no copy of the store was used and no commit
/// was read.
pub(super) fn emit_unfinished(
    inputs: &PassInputs,
    pass: &str,
    at: DateTime<Utc>,
    reason: FleetSyncReason,
) {
    let loom = Provenance::current();
    if !loom.is_valid() {
        return;
    }
    offer(FleetSyncRecord {
        pass: pass.to_string(),
        outcome: FleetSyncOutcome::Error,
        reason: Some(reason),
        stage: Some(FleetSyncStage::Pass),
        cached: false,
        store_repo: inputs.location.repo.clone(),
        commit: None,
        host: inputs.host.clone(),
        at,
        loom,
    });
}

fn hold() -> &'static Mutex<VecDeque<FleetSyncRecord>> {
    static HOLD: OnceLock<Mutex<VecDeque<FleetSyncRecord>>> = OnceLock::new();
    HOLD.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Set by [`release_held`]: the observers have started, so the ops sink is
/// settled for the rest of the process and nothing is held any more.
static RELEASED: AtomicBool = AtomicBool::new(false);

fn offer(record: FleetSyncRecord) {
    if RELEASED.load(Ordering::Acquire) || crate::observability::ops::records_exported() {
        crate::observability::ops::emit_record(TelemetryRecord::FleetSync(record));
        return;
    }
    let mut held = hold()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if held.len() >= HOLD_CAPACITY {
        log::warn!(
            "fleet_sync: {HOLD_CAPACITY} loom.fleet.sync records held before the exporters \
             started, dropped {} {} for {}",
            record.outcome.as_str(),
            record.pass,
            record.store_repo
        );
        return;
    }
    held.push_back(record);
}

/// Hand the records held before the observers started to the ops sink they
/// just registered — the startup pass's above all. With no OTLP exporter
/// (`observability` off) there is no sink to hand them to: they are dropped,
/// and so is every later record, without being held again.
///
/// Call once, after `observability::spawn_task`. Later calls only re-offer
/// whatever was held since, which is nothing.
pub fn release_held() {
    RELEASED.store(true, Ordering::Release);
    let held = {
        let mut guard = hold()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    };
    let count = held.len();
    for record in held {
        crate::observability::ops::emit_record(TelemetryRecord::FleetSync(record));
    }
    if count > 0 {
        log::debug!(
            "fleet_sync: released {count} loom.fleet.sync record(s) held for the exporters"
        );
    }
}

/// Forget the hold and the release, as a fresh process would have them.
#[cfg(test)]
pub(super) fn reset_for_test() {
    RELEASED.store(false, Ordering::Release);
    hold()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
