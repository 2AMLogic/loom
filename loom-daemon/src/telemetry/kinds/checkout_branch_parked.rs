//! `checkout.branch_parked` (#16000): a clean primary checkout left on a
//! non-default branch with unpushed commits was parked — the branch kept
//! intact, a rescue ref recorded at its tip, and the checkout returned to the
//! default branch.
//!
//! # Why this kind exists
//!
//! Operator ruling on #16000 (2026-12-02): when a primary checkout sits on a
//! local review branch with unpushed commits (not a pull request's head) and a
//! clean tree, switching back to the default branch loses nothing as long as
//! the local branch stays intact and the park is recorded in the telemetry
//! store so operators can find and inspect parked branches across the fleet.
//!
//! **OTLP only.** The scalars ride as `loom.checkout.*` attributes
//! ([`CHECKOUT_BRANCH_PARKED_LOG_ATTRIBUTE_KEYS`], the same keys
//! `checkout.external_change` and `checkout.fast_forward` already export, which
//! the collector's log `keep_keys` lists; contract-tested). The body is the
//! record's JSON, which carries the checkout root, parked branch name, default
//! branch, rescue ref and unpushed commit count. **Provenance is required.**

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::telemetry::provenance::Provenance;
use crate::telemetry::RepoVisibility;

/// What `loom.checkout.kind` carries on this kind.
pub const MOVE_KIND: &str = "park-branch";

/// Every log attribute key `checkout.branch_parked` exports.
pub const CHECKOUT_BRANCH_PARKED_LOG_ATTRIBUTE_KEYS: &[&str] = &[
    "loom.checkout.change_id",
    "loom.checkout.kind",
    "loom.checkout.ref",
    "loom.checkout.from_sha",
    "loom.checkout.to_sha",
    "loom.checkout.version",
    "loom.checkout.revision",
    "loom.checkout.tree_state",
    "loom.checkout.provenance_complete",
];

/// The `checkout.branch_parked` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutBranchParkedRecord {
    /// Stable id: a hash of root, ref, from, to and timestamp.
    pub change_id: String,
    /// `owner/repo` from the checkout's `origin`, when it parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Private until resolved: a missing tag never decodes to public.
    #[serde(default)]
    pub visibility: RepoVisibility,
    /// The registered root.
    pub root: String,
    /// The host whose checkout was parked.
    pub host: String,
    /// The short name of the non-default branch that was kept (e.g. `pr188-review`).
    pub branch: String,
    /// The full ref of the parked branch (`refs/heads/<branch>`).
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The default branch the checkout was returned to (e.g. `main`).
    pub default_branch: String,
    /// The rescue ref written (or reused) at `from_sha` (`refs/loom/rescue/<ts>`).
    pub rescue_ref: String,
    /// Number of commits on the parked branch not on `origin/<default_branch>`.
    pub unpushed_commits: u64,
    /// Full commit SHA of the parked branch's tip.
    pub from_sha: String,
    /// Full commit SHA after switching back to `default_branch`.
    pub to_sha: String,
    /// When the self-heal parked the branch.
    pub at: DateTime<Utc>,
    /// The observing build.
    pub loom: Provenance,
}

impl CheckoutBranchParkedRecord {
    /// Whether the record carries valid provenance.
    #[must_use]
    pub fn has_provenance(&self) -> bool {
        self.loom.is_valid()
    }
}
