//! The inputs a PR step saw, as one comparable value (#16722).
//!
//! The captain's no-progress hold ([`crate::fleet_dispatch::table`], #12541)
//! decides by time alone: once a hold ends, the next draw launches a session
//! even when nothing about the PR changed since the last run found nothing to
//! do, and a hold never ends early when something did change. An
//! [`InputFingerprint`] lets the captain decide by the inputs instead: the
//! worker sends one with a no-progress `release` (what the PR looked like
//! after the run) and with each `claim` (what the draw sees now), and the
//! captain refuses a claim whose inputs equal the stored ones and drops the
//! hold at once when they differ.
//!
//! # Fields
//!
//! Each field is `Some(value)` when it was read (an empty set has a value of
//! its own, see [`labels_field`] and [`trusted_field`]) and `None` when it
//! could not be read (a failed or budget-truncated read). The two are never
//! confused: a fingerprint with any field the kind uses unread is
//! **incomplete**, and an incomplete fingerprint on either side compares as
//! [`Comparison::Incomparable`], which keeps the time-only behaviour.
//!
//! - `head`: the PR head SHA.
//! - `base`: the base branch SHA. Used for the merge kinds only
//!   ([`MERGE_KINDS`]): a new base can make a held or refused merge go.
//! - `labels`: [`labels_field`] — the PR's labels with retired names read as
//!   their replacement and the claim labels (`kind: claim` in the label
//!   registry: `loom:reviewing`, `loom:treating`, …) left out.
//! - `checks`: the required-check rollup at the head, as
//!   [`crate::judge_backstop::HeadCi::fingerprint`] spells it (pending flag
//!   plus a digest of the failing set).
//! - `trusted`: [`trusted_field`] — the identity of the trusted comments and
//!   reviews, with the dispatch's own bookkeeping comments (lease records,
//!   claim activity, stand-downs) left out.
//!
//! Pure: no I/O.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The step kinds (the [`crate::work_finder::step_item::Step`] wire names)
/// whose no-progress runs are compared by input (#16722). Any other kind
/// keeps the time-only hold.
pub const SCOPED_KINDS: [&str; 4] = [
    "judge",
    "doctor",
    "champion_merge",
    "champion_hold_reevaluate",
];

/// The scoped kinds that decide a merge, for which the base SHA is an input.
pub const MERGE_KINDS: [&str; 2] = ["champion_merge", "champion_hold_reevaluate"];

/// Comment markers the dispatch itself writes while it holds or gives back
/// an item. A comment carrying one is the run's own bookkeeping, never a new
/// input: a step's lease record, renewal or release must not read as a
/// change to the PR.
pub const BOOKKEEPING_MARKERS: [&str; 6] = [
    "<!-- loom:lease",
    "<!-- loom:pr-lease",
    "<!-- loom:claim-activity",
    "<!-- loom:standdown",
    "<!-- loom:roll-step-release",
    "<!-- loom:roll-requeue",
];

/// The inputs one PR step saw. See the module docs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputFingerprint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted: Option<String>,
}

/// How two fingerprints of one kind compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    /// Every input the kind uses was read on both sides, and all match.
    Equal,
    /// Every input the kind uses was read on both sides, and one differs.
    Changed,
    /// The kind is out of scope, or an input was not read on one side: the
    /// fingerprints prove nothing either way.
    Incomparable,
}

/// Whether `kind` is compared by input.
#[must_use]
pub fn is_scoped(kind: &str) -> bool {
    SCOPED_KINDS.contains(&kind)
}

/// Whether `kind` decides a merge (its base SHA is an input).
#[must_use]
pub fn is_merge_kind(kind: &str) -> bool {
    MERGE_KINDS.contains(&kind)
}

impl InputFingerprint {
    /// The inputs `kind` uses, in a fixed order; `None` for an unread one.
    fn used(&self, kind: &str) -> Vec<Option<&str>> {
        let mut v = vec![
            self.head.as_deref(),
            self.labels.as_deref(),
            self.checks.as_deref(),
            self.trusted.as_deref(),
        ];
        if is_merge_kind(kind) {
            v.push(self.base.as_deref());
        }
        v
    }

    /// Whether every input `kind` uses was read. An empty head or base SHA
    /// is a malformed read, not an observation.
    #[must_use]
    pub fn is_complete_for(&self, kind: &str) -> bool {
        let shas_ok = self.head.as_deref().is_some_and(|h| !h.is_empty())
            && (!is_merge_kind(kind) || self.base.as_deref().is_some_and(|b| !b.is_empty()));
        shas_ok && self.used(kind).iter().all(Option::is_some)
    }

    /// Compare `self` with `other` for a step of `kind` (module docs).
    #[must_use]
    pub fn compare(&self, other: &Self, kind: &str) -> Comparison {
        if !is_scoped(kind) || !self.is_complete_for(kind) || !other.is_complete_for(kind) {
            return Comparison::Incomparable;
        }
        if self.used(kind) == other.used(kind) {
            Comparison::Equal
        } else {
            Comparison::Changed
        }
    }
}

/// The first 16 hex chars of `text`'s SHA-256 digest.
fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..16].to_string()
}

/// Whether `name` is a claim label: the dispatch's own bookkeeping while a
/// step runs, never an input.
#[must_use]
pub fn is_bookkeeping_label(name: &str) -> bool {
    crate::label_registry::Registry::embedded()
        .with_kind("claim")
        .contains(&name)
}

/// The `labels` field for a PR carrying `labels`: retired names read as their
/// replacement (a retired label with none is dropped), claim labels left out,
/// then sorted and de-duplicated, so the order the forge lists them in and an
/// unmigrated alias never read as a change. No labels at all is an observed
/// value of its own.
#[must_use]
pub fn labels_field<'a>(labels: impl IntoIterator<Item = &'a str>) -> String {
    let reg = crate::label_registry::Registry::embedded();
    let mut names: Vec<String> = labels
        .into_iter()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .filter_map(|n| match reg.get_retired(n) {
            Some(r) => r.replaced_by.clone(),
            None => Some(n.to_string()),
        })
        .filter(|n| !is_bookkeeping_label(n))
        .collect();
    names.sort();
    names.dedup();
    format!("l{}:{}", names.len(), digest(&names.join("\n")))
}

/// Whether a comment `body` is the dispatch's own bookkeeping
/// ([`BOOKKEEPING_MARKERS`]).
#[must_use]
pub fn is_bookkeeping_comment(body: &str) -> bool {
    BOOKKEEPING_MARKERS.iter().any(|m| body.contains(m))
}

/// The `trusted` field for the trusted comments and reviews `entries`, each
/// `(id, body)`: the caller has already kept only trusted authors, and names
/// each entry so comment and review ids cannot collide (e.g. `c123`,
/// `r456`). Bookkeeping comments are left out; the rest are sorted by id, so
/// any new trusted input (a review at the same head included) changes the
/// value and a lease renewal does not. None at all is an observed value of
/// its own.
#[must_use]
pub fn trusted_field<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut ids: Vec<&str> = entries
        .into_iter()
        .filter(|(_, body)| !is_bookkeeping_comment(body))
        .map(|(id, _)| id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    format!("t{}:{}", ids.len(), digest(&ids.join("\n")))
}

#[cfg(test)]
#[path = "input_fingerprint_tests.rs"]
mod tests;
