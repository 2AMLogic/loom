//! `main_ci_watch.event` (#16710): a protected merge landing, the revert that
//! followed it, or the watch that could not conclude — exported to OTLP.
//!
//! # Why this kind exists
//!
//! A kept-set or critical-file PR merged through Loom's protected path lands
//! without a human at the merge button. What stands in for that human is a
//! record: which PR auto-merged, as which commit, and whether it was reverted.
//! `champion.run` says a Champion step merged something; nothing tied that
//! merge to the commit its required CI then judged, or to the revert a red
//! verdict produced. This kind is that tie.
//!
//! # Semantics
//!
//! One record per event, at most three per watch, each emitted exactly once
//! across restarts (the per-workspace `seen/` marker the producer writes
//! first):
//!
//! - `landed` — the merge was tied to the commit it became on the default
//!   branch. Carries the repository, the PR, the admitted head and the landed
//!   SHA. This is the auto-merge record.
//! - `reverted` — the revert landed. Same repository, PR and landed SHA, plus
//!   the revert PR and the commit the revert landed as: the link back to the
//!   merge.
//! - `unresolved` — the watch ended without a verdict or without a revert.
//!   `reason` is the token from the watch's `detail` (`ci_never_settled`,
//!   `revert_conflict`, `revert_merge_refused`, …).
//!
//! `at` is when the watch reached the event; `secs_since_landing` is how
//! long after the merge. There is no policy-version constant, so the build
//! provenance is the version stamp. **OTLP only; provenance is required.**
//! No free text beyond the closed reason tokens, check names and SHAs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::telemetry::provenance::Provenance;

/// Every log attribute key this kind exports besides `loom.kind`,
/// `loom.record_id`, `loom.repo` and `loom.pr_number` (already kept). The
/// collector's `transform/privacy` log `keep_keys` must list each.
pub const MAIN_CI_WATCH_LOG_ATTRIBUTE_KEYS: &[&str] = &[
    "loom.main_ci_watch.event",
    "loom.main_ci_watch.reason",
    "loom.main_ci_watch.head_sha",
    "loom.main_ci_watch.landed_sha",
    "loom.main_ci_watch.revert_pr",
    "loom.main_ci_watch.revert_sha",
    "loom.main_ci_watch.secs_since_landing",
    "loom.main_ci_watch.version",
    "loom.main_ci_watch.revision",
    "loom.main_ci_watch.provenance_complete",
];

/// `event` values.
pub mod event {
    pub const LANDED: &str = "landed";
    pub const REVERTED: &str = "reverted";
    pub const UNRESOLVED: &str = "unresolved";
}

/// The `main_ci_watch.event` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainCiWatchRecord {
    /// One of [`event`].
    pub event: String,
    /// `owner/repo`, lower-cased.
    pub repo: String,
    /// The PR merged through the protected path.
    pub pr: u32,
    /// The admitted PR head the watch was registered for.
    pub head: String,
    /// The commit the PR became on the default branch.
    pub landed_sha: String,
    /// `unresolved`: the reason token. `landed` / `reverted` on a red
    /// verdict: absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The required contexts that concluded failing, once the verdict is red.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Vec<String>>,
    /// `reverted` / `unresolved`: the revert PR, when one was opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_pr: Option<u32>,
    /// `reverted`: the commit the revert landed as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_sha: Option<String>,
    /// `at` minus the PR's `merged_at`, when both parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secs_since_landing: Option<i64>,
    /// When the watch reached this event.
    pub at: DateTime<Utc>,
    /// The emitting build.
    pub loom: Provenance,
}
