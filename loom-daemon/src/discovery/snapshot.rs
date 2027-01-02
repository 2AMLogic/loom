//! The snapshot value: one repo's open items as a tick read them, from either
//! backend.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::chain::Tier;
use crate::forge_listing::RestIssue;
use crate::forge_pull_listing::RestPull;

/// Where a repo's rows came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The fleet mirror's worklist.
    Worklist,
    /// A per-repo forge listing.
    Listing,
}

/// What the worklist said about one repo (`status`). Anything but
/// [`RepoStatus::Ok`] sends that repo to the fallback tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoStatus {
    /// The mirror vouches for the repo's rows.
    #[default]
    Ok,
    /// The mirror has never heard of the repo, or cannot vouch for it.
    Unknown,
    /// The mirror is still loading the repo.
    Backfilling,
    /// The mirror failed on this repo.
    Error,
}

impl RepoStatus {
    /// The wire value; an unrecognised one reads as [`Self::Error`] (not
    /// vouched for), an absent one as [`Self::Ok`].
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("ok") => Self::Ok,
            Some("unknown") => Self::Unknown,
            Some("backfilling") => Self::Backfilling,
            Some(_) => Self::Error,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unknown => "unknown",
            Self::Backfilling => "backfilling",
            Self::Error => "error",
        }
    }
}

/// A repo's freshness as the mirror last reported it. A stale repo is served
/// anyway, because claims and merges re-read the forge live. This view is only
/// recorded; a repo the mirror cannot vouch for at all (unknown, gone, never
/// reconciled) is refused earlier, by `TickWorklist::repo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatermarkView {
    pub last_event_at: Option<DateTime<Utc>>,
    pub last_reconciled_at: Option<DateTime<Utc>>,
    pub latest_seq: u64,
}

impl WatermarkView {
    /// The newer of the two evidence times.
    #[must_use]
    pub fn newest(&self) -> Option<DateTime<Utc>> {
        self.last_event_at.max(self.last_reconciled_at)
    }

    /// How old the newest evidence is at `now`, in seconds (never negative).
    #[must_use]
    pub fn age_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        let age = (now - self.newest()?).num_seconds();
        Some(u64::try_from(age).unwrap_or(0))
    }
}

/// The check summary of a PR's head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checks {
    /// `pending`, `success` or `failure`, as sent.
    pub state: String,
    pub started_at: Option<String>,
}

/// The fields discovery reads that a listing row has no slot for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemExtras {
    pub assignees: Vec<String>,
    pub blocked_by_total: Option<u32>,
    pub blocked_by_open: Option<u32>,
    /// PRs only.
    pub checks: Option<Checks>,
}

/// One repo of the tick's snapshot.
#[derive(Debug, Clone)]
pub struct RepoSnapshot {
    /// The forge slug as the caller named it.
    pub slug: String,
    pub source: Source,
    /// The discovery tier recorded for this repo. For a per-repo listing,
    /// this comes from the chain config.
    pub tier: Tier,
    /// The worklist's `status` for the repo ([`RepoStatus::Ok`] off the
    /// worklist).
    pub status: RepoStatus,
    /// Every open issue and PR (PRs carry [`RestIssue::is_pull_request`]),
    /// each with its `labels_at` where the source has it.
    pub rows: Vec<RestIssue>,
    /// The open PRs' head, base and draft facts; `None` when the open-PR
    /// listing could not be read (Direct only).
    pub pulls: Option<Vec<RestPull>>,
    /// Number → the fields a row cannot carry.
    pub extras: BTreeMap<u32, ItemExtras>,
    /// The mirror's watermark for the repo (Mirror only).
    pub watermark: Option<WatermarkView>,
}

/// What the tick span records about discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotStats {
    pub backend: &'static str,
    /// The most degraded tier recorded across the tick's repos
    /// (`mirror` < `gateway` < `gh` < `none`). The `route` label on
    /// `loom.forge.calls` records the actual path of each listing request.
    pub tier: &'static str,
    /// Why some repo left the first tier: `transport`, `status`, `auth`,
    /// `malformed`, `not_live`, `repo_status`, `reserve`, `breaker`, ...
    pub fallback_reason: Option<String>,
    /// The repos listed through a fallback tier this tick (not paced out).
    pub fallback_repos: Vec<String>,
    /// `ok`, `not_modified` or `error`; Mirror only. `error` when any of the
    /// tick's worklist requests failed; `not_modified` only when every one
    /// answered `304` against a matching cached body (#18139).
    pub worklist_outcome: Option<&'static str>,
    /// The class of the first failed worklist request when
    /// [`Self::worklist_outcome`] is `error`.
    pub worklist_error_class: Option<&'static str>,
    /// The tick's worklist wait: the slowest of its requests, which go out
    /// together under one deadline. Mirror only.
    pub worklist_latency_ms: Option<u64>,
    /// Every worklist request answered `304`, Mirror only.
    pub not_modified: Option<bool>,
    /// Repos the tick read, by the worklist's `status` (the repos the
    /// gather asked for; a repo no request named or the answer omitted
    /// counts as `unknown`, a repo whose request failed as `error`).
    pub repos: usize,
    pub repos_ok: usize,
    pub repos_unknown: usize,
    pub repos_backfilling: usize,
    pub repos_error: usize,
    pub items: usize,
    /// Age of the stalest repo's newest evidence, Mirror only.
    pub oldest_watermark_age_secs: Option<u64>,
    /// All worklist repos with missing or over-age watermark evidence.
    pub stale_repos: usize,
    /// Per-repo forge listing calls made for discovery: 0 while every repo
    /// is served by the mirror tier. (Per-item gate reads, such as hold
    /// markers and CI at a Judge head, are not listings and are counted
    /// elsewhere.)
    pub discovery_forge_reads: u64,
    /// Live per-item reads the snapshot cannot answer (#12317), by kind.
    pub live_reads: LiveReads,
    /// Drawn steps of each scoped kind that got inputs, and why the rest did not (#16781).
    pub step_inputs: crate::step_dispatch::input_fingerprint::InputCounts,
}

/// The per-item reads of the step gather that stay live on a worklist host
/// (#12317): the mirror holds neither the merged-PR closes-graph nor
/// comments. `ci` counts the Judge heads the snapshot had no check summary
/// for, so the gather read CI itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveReads {
    pub landed: u64,
    pub markers: u64,
    pub ci: u64,
}
