//! Fleet discovery (#12306, #12311; slices of #12304): what work exists, read
//! once per step tick into one [`TickSnapshot`].
//!
//! One interface, a config-chosen chain of tiers ([`chain`]):
//!
//! - **Mirror** (`forge.mirror.discovery = "worklist"`): per tick, one or
//!   more `GET /v1/mirror/worklist?repos=…` requests naming the repos the
//!   gather will list, each conditional on the ETag of the last request
//!   that named the same repos; a `304` reuses that request's in-memory
//!   `(etag, body)` ([`mirror`], #18139). A vouched repo with `status: ok`
//!   needs no per-repo forge listing.
//! - **Gateway / `gh`**: the direct backend's ETag-cached per-repo
//!   listings ([`direct`]). Gateway configuration sets the listing tier to
//!   `gateway`; the router chooses the request path by owner. In worklist
//!   mode these listings are fallback reads and
//!   **capped** ([`fallback`]): a repo the worklist cannot answer for (the
//!   request naming it failed, or its `status` is not `ok`) is listed at the
//!   backstop pace, not every tick; between listings the tick draws from the
//!   last one. A gateway reserve refusal ends that tick's discovery without
//!   tripping the rate-limit breaker.
//! - **None**: every configured tier failed for a repo; no draw from it this
//!   tick.
//!
//! There is never a writer tier. The step gather gets its listing from the
//! tick's snapshot ([`TickSnapshot::repo`]) and can still make per-item
//! reads. Other listing readers consume the snapshot through
//! [`published`] (#12307). Claim,
//! lease, label-transition and merge reads stay live
//! (ADR-0021 invariant 3): this module never serves them.

pub mod chain;
pub mod direct;
pub mod fallback;
pub mod mirror;
pub mod published;
pub mod recheck;
pub mod snapshot;
pub mod worklist;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};

pub use chain::{BackendKind, Chain, Mode, Tier};
pub use snapshot::{
    Checks, ItemExtras, LiveReads, RepoSnapshot, RepoStatus, SnapshotStats, Source, WatermarkView,
};

use fallback::{ListFailure, Served};

/// One repo a tick reads: what Direct needs to list it.
#[derive(Debug, Clone)]
pub struct Target {
    /// The forge slug (`owner/name`).
    pub slug: String,
    pub gh_bin: PathBuf,
    pub root_dir: PathBuf,
    /// Where this repo is when the mirror cannot hold it
    /// ([`Self::checked_for_mirror`]): it is never named to the mirror nor
    /// served a worklist row, even one under the same slug (#18139). `None`
    /// for a `github.com` repo, and on the direct backend, which asks no
    /// mirror.
    pub off_mirror: Option<crate::forge_mirror::OffMirror>,
}

impl Target {
    /// What caches know this repo by: the lowercase slug, under its host when
    /// it is off the mirror, so equal slugs on two forges stay apart.
    #[must_use]
    pub fn key(&self) -> String {
        let slug = self.slug.to_ascii_lowercase();
        match &self.off_mirror {
            Some(off) => format!("{}/{slug}", off.label()),
            None => slug,
        }
    }

    /// The GitHub host this repo is known to be on when `gh` would not go
    /// there by itself: every read of the repo names it (#18139).
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        match &self.off_mirror {
            Some(crate::forge_mirror::OffMirror::Host(host)) => Some(host),
            _ => None,
        }
    }

    /// Whether no read may name this repo, because its host is unknown.
    #[must_use]
    pub fn is_ambiguous(&self) -> bool {
        self.off_mirror == Some(crate::forge_mirror::OffMirror::Ambiguous)
    }

    /// The slug to name to the mirror, or `None` when it cannot hold the repo.
    #[must_use]
    pub fn mirror_slug(&self) -> Option<&str> {
        self.off_mirror.is_none().then_some(self.slug.as_str())
    }
}

/// Lists one repo through the direct backend: `(target, reads counter, tier
/// to record)`.
type Lister = dyn Fn(&Target, &AtomicU64, Tier) -> Result<RepoSnapshot> + Send + Sync + 'static;

/// The discovery state across ticks: the Mirror tier's last worklist and
/// ETag, and the fallback tiers' last listings. Both in memory only, owned
/// by the step driver, dropped on restart.
pub struct Discovery {
    mirror: mirror::MirrorBackend,
    fallback: Arc<Mutex<fallback::Fallback>>,
}

impl Default for Discovery {
    fn default() -> Self {
        Self::with_backstop(crate::work_finder::resolve_interval())
    }
}

impl Discovery {
    /// A discovery whose fallback tiers list a repo at most once per
    /// `backstop` (the work finder's base cadence).
    #[must_use]
    pub fn with_backstop(backstop: std::time::Duration) -> Self {
        // #12314: an on-demand snapshot taken before the first tick leaves
        // its worklist and ETag here, so that tick gets a `304`.
        let mut discovery = Self::unseeded(backstop);
        if let Some(mirror) = published::take_mirror_seed() {
            discovery.mirror = mirror;
        }
        discovery
    }

    /// [`Self::with_backstop`] without the on-demand seed.
    fn unseeded(backstop: std::time::Duration) -> Self {
        Self {
            mirror: mirror::MirrorBackend::default(),
            fallback: Arc::new(Mutex::new(fallback::Fallback::new(backstop))),
        }
    }

    /// Start a tick's snapshot from `chain`. `targets` are the repos the
    /// gather will list that the mirror can hold ([`Target::mirror_slug`]):
    /// the Mirror tier asks the worklist for them now, in
    /// batches (#18139; none for no target), and the direct backend reads
    /// each repo when the gather asks for it (its listings keep the gather's
    /// per-repo read deadline and concurrency).
    pub fn begin_tick<T: AsRef<str>>(
        &mut self,
        chain: Chain,
        now: DateTime<Utc>,
        targets: impl IntoIterator<Item = T>,
    ) -> TickSnapshot {
        let order = next_order();
        let state = match chain.backend() {
            BackendKind::Direct => State::Direct,
            BackendKind::Mirror => State::Mirror(self.mirror.fetch(targets)),
        };
        self.snapshot(chain, state, now, order)
    }

    /// Like [`Self::begin_tick`] for a worklist chain with the requests
    /// given, so tests need no network: `fetch` answers each batch, with the
    /// ETag it revalidates.
    pub fn begin_mirror_tick_with<T: AsRef<str>>(
        &mut self,
        chain: Chain,
        now: DateTime<Utc>,
        targets: impl IntoIterator<Item = T>,
        fetch: impl FnMut(&[String], Option<&str>) -> mirror::Fetched,
    ) -> TickSnapshot {
        let order = next_order();
        let state = State::Mirror(self.mirror.fetch_with(targets, fetch));
        self.snapshot(chain, state, now, order)
    }

    fn snapshot(&self, chain: Chain, state: State, now: DateTime<Utc>, order: u64) -> TickSnapshot {
        TickSnapshot {
            order,
            state,
            chain,
            now,
            repos: Mutex::new(BTreeMap::new()),
            notes: Mutex::new(Notes::default()),
            direct_reads: AtomicU64::new(0),
            live_landed: AtomicU64::new(0),
            live_markers: AtomicU64::new(0),
            live_ci: AtomicU64::new(0),
            reserve_hit: AtomicBool::new(false),
            fallback: self.fallback.clone(),
            lister: if chain.is_fleet() {
                // #12312: on the fleet the `gh` tier runs isolated.
                Box::new(direct::read_repo_fleet)
            } else {
                Box::new(direct::read_repo)
            },
        }
    }
}

/// The place of a snapshot begun now among all this process took. It is drawn
/// before the worklist is asked, so a higher one never holds older rows.
fn next_order() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

enum State {
    Direct,
    Mirror(mirror::TickWorklist),
}

/// What the tick's span records, gathered as repos are read.
#[derive(Default)]
struct Notes {
    /// Per repo read: the discovery tier recorded on the snapshot.
    tiers: BTreeMap<String, Tier>,
    /// Per repo read: what the worklist said (Mirror only).
    statuses: BTreeMap<String, RepoStatus>,
    /// Repos listed through a fallback tier this tick.
    listed: Vec<String>,
    /// Repositories served from stale mirror watermarks or last-good fallbacks.
    stale: BTreeSet<String>,
    /// Why a repo left the first tier: the first reserve or breaker refusal
    /// if any, else the first miss.
    reason: Option<&'static str>,
    /// Drawn steps of each scoped kind that got inputs, and why the rest did not (#16781).
    step_inputs: crate::step_dispatch::input_fingerprint::InputCounts,
}

impl Notes {
    fn reason(&mut self, reason: &'static str) {
        let strong = matches!(reason, "reserve" | "breaker");
        let held_strong = matches!(self.reason, Some("reserve" | "breaker"));
        if self.reason.is_none() || (strong && !held_strong) {
            self.reason = Some(reason);
        }
    }
}

/// The one snapshot of a step tick (module docs).
pub struct TickSnapshot {
    /// When this snapshot was begun, relative to others ([`next_order`]).
    order: u64,
    state: State,
    chain: Chain,
    now: DateTime<Utc>,
    repos: Mutex<BTreeMap<String, Arc<RepoSnapshot>>>,
    notes: Mutex<Notes>,
    direct_reads: AtomicU64,
    /// Per-item reads that stay live (#12317, [`LiveReads`]).
    live_landed: AtomicU64,
    live_markers: AtomicU64,
    live_ci: AtomicU64,
    /// The gateway refused a listing for its reserve: no more listings this
    /// tick.
    reserve_hit: AtomicBool,
    fallback: Arc<Mutex<fallback::Fallback>>,
    lister: Box<Lister>,
}

impl TickSnapshot {
    /// Replace the direct listing, for tests.
    #[cfg(test)]
    fn with_lister(
        mut self,
        lister: impl Fn(&Target, &AtomicU64, Tier) -> Result<RepoSnapshot> + Send + Sync + 'static,
    ) -> Self {
        self.lister = Box::new(lister);
        self
    }

    #[must_use]
    pub fn kind(&self) -> BackendKind {
        match self.state {
            State::Direct => BackendKind::Direct,
            State::Mirror(_) => BackendKind::Mirror,
        }
    }

    /// One repo's part of the snapshot.
    ///
    /// # Errors
    ///
    /// Direct: the item listing's (all-or-nothing). Worklist chain: every
    /// tier failed for this repo (tier `none`): the caller draws nothing
    /// from it this tick.
    pub fn repo(&self, target: &Target) -> Result<Arc<RepoSnapshot>> {
        let key = target.key();
        if let Some(hit) = self.lock(&self.repos).get(&key) {
            return Ok(hit.clone());
        }
        // Not under a lock: listings are forge reads, and several repos are
        // gathered at once (#12256).
        let read = match &self.state {
            State::Direct => self.read_direct(target, &key),
            State::Mirror(w) => match target
                .mirror_slug()
                .ok_or(mirror::Miss::NotInWorklist)
                .and_then(|slug| w.repo_with_freshness(slug, self.now))
            {
                Ok((repo, freshness)) => {
                    let mut notes = self.lock(&self.notes);
                    if freshness == mirror::Freshness::Stale {
                        notes.stale.insert(key.clone());
                    }
                    notes.tiers.insert(key.clone(), Tier::Mirror);
                    notes.statuses.insert(key.clone(), RepoStatus::Ok);
                    Ok(repo)
                }
                Err(miss) => self.read_fallback(target, &key, &miss),
            },
        }?;
        self.lock(&self.repos).insert(key, read.clone());
        Ok(read)
    }

    /// Whether this tick served stale rows. They cannot verify a current
    /// PR head and the draw holds Builder steps from this repo. `key` is the
    /// repo's [`Target::key`].
    pub(crate) fn stale_listing(&self, key: &str) -> bool {
        self.lock(&self.notes)
            .stale
            .contains(&key.to_ascii_lowercase())
    }

    fn read_direct(&self, target: &Target, key: &str) -> Result<Arc<RepoSnapshot>> {
        let listed = (self.lister)(target, &self.direct_reads, self.chain.listing_tier());
        let mut notes = self.lock(&self.notes);
        match listed {
            Ok(repo) => {
                notes.tiers.insert(key.to_string(), repo.tier);
                Ok(Arc::new(repo))
            }
            Err(e) => {
                notes.tiers.insert(key.to_string(), Tier::None);
                Err(e)
            }
        }
    }

    /// The worklist could not answer for this repo: the next tier, capped.
    fn read_fallback(
        &self,
        target: &Target,
        key: &str,
        miss: &mirror::Miss,
    ) -> Result<Arc<RepoSnapshot>> {
        {
            let mut notes = self.lock(&self.notes);
            notes.statuses.insert(key.to_string(), miss.status());
            notes.reason(miss.reason());
        }
        let served = self.serve_fallback(target, key);
        let mut notes = self.lock(&self.notes);
        match served {
            Served::Listed(repo) => {
                notes.tiers.insert(key.to_string(), repo.tier);
                notes.listed.push(key.to_string());
                Ok(repo)
            }
            Served::Paced(repo) => {
                notes.tiers.insert(key.to_string(), repo.tier);
                Ok(repo)
            }
            Served::Stale(repo, failure) => {
                notes.stale.insert(key.to_string());
                notes.tiers.insert(key.to_string(), repo.tier);
                notes.reason(failure.reason);
                Ok(repo)
            }
            Served::Failed(failure) => {
                notes.tiers.insert(key.to_string(), Tier::None);
                notes.reason(failure.reason);
                Err(anyhow!(
                    "discovery: no tier answered for {} (worklist: {}; fallback: {}: {})",
                    target.slug,
                    miss.reason(),
                    failure.reason,
                    failure.detail
                ))
            }
        }
    }

    fn serve_fallback(&self, target: &Target, key: &str) -> Served {
        let now = Instant::now();
        if self.reserve_hit.load(Ordering::Relaxed) {
            return self.lock(&self.fallback).without_listing(
                key,
                ListFailure {
                    reason: "reserve",
                    detail: "discovery ended for the tick".into(),
                },
            );
        }
        // audited (#16431): the arm only returns; the fallback lock is retaken after this expression
        #[allow(clippy::significant_drop_in_scrutinee)]
        if let Some(served) = self.lock(&self.fallback).paced(key, now) {
            return served;
        }
        let listed = self.list_fallback(target);
        self.lock(&self.fallback).finish(key, now, listed)
    }

    /// One fallback listing, unless the rate-limit breaker is open.
    fn list_fallback(&self, target: &Target) -> Result<RepoSnapshot, ListFailure> {
        if crate::rate_limit_breaker::global_skip_pass("discovery_fallback") {
            return Err(ListFailure {
                reason: "breaker",
                detail: "the rate-limit breaker is open".into(),
            });
        }
        (self.lister)(target, &self.direct_reads, self.chain.listing_tier()).map_err(|e| {
            // A reserve refusal is its own outcome: it ends the tick's
            // discovery and the breaker is left alone (#12310).
            let reserve = crate::gh_invocation::purpose::discovery_ended();
            if reserve {
                self.reserve_hit.store(true, Ordering::Relaxed);
            }
            ListFailure {
                reason: if reserve { "reserve" } else { "listing" },
                detail: format!("{e:#}"),
            }
        })
    }

    /// Record live per-item reads the gather made this tick (#12317):
    /// closes-graph queries, hold-marker comment reads, and CI reads for a
    /// head the snapshot had no check summary for.
    pub fn note_live_reads(&self, landed: u64, markers: u64, ci: u64) {
        self.live_landed.fetch_add(landed, Ordering::Relaxed);
        self.live_markers.fetch_add(markers, Ordering::Relaxed);
        self.live_ci.fetch_add(ci, Ordering::Relaxed);
    }

    /// Record one repo's scoped step input counts (#16781,
    /// `step_dispatch::gather::fill_step_inputs`).
    pub fn note_step_inputs(&self, stats: &crate::step_dispatch::input_fingerprint::InputCounts) {
        let mut notes = self.lock(&self.notes);
        for (kind, counts) in stats {
            notes.step_inputs.entry(kind).or_default().add(counts);
        }
    }

    /// Every repo read so far this tick, for other readers (#12307). They
    /// know a repo by its bare slug, so one that is off the mirror
    /// ([`Target::off_mirror`]) is left out: it could pass for the
    /// `github.com` repo of the same name.
    #[must_use]
    pub fn repos(&self) -> Vec<Arc<RepoSnapshot>> {
        self.lock(&self.repos)
            .iter()
            .filter(|(key, repo)| key.eq_ignore_ascii_case(&repo.slug))
            .map(|(_, repo)| repo.clone())
            .collect()
    }

    /// What the tick span records.
    #[must_use]
    pub fn stats(&self) -> SnapshotStats {
        let items = self.lock(&self.repos).values().map(|r| r.rows.len()).sum();
        let notes = self.lock(&self.notes);
        let worst = notes.tiers.values().copied().max();
        let mut stats = SnapshotStats {
            backend: self.kind().as_str(),
            tier: worst
                .unwrap_or(match &self.state {
                    State::Direct => self.chain.listing_tier(),
                    State::Mirror(w) if w.error_class().is_none() => Tier::Mirror,
                    State::Mirror(_) => Tier::None,
                })
                .as_str(),
            repos: notes.tiers.len(),
            items,
            discovery_forge_reads: self.direct_reads.load(Ordering::Relaxed),
            live_reads: LiveReads {
                landed: self.live_landed.load(Ordering::Relaxed),
                markers: self.live_markers.load(Ordering::Relaxed),
                ci: self.live_ci.load(Ordering::Relaxed),
            },
            step_inputs: notes.step_inputs.clone(),
            ..SnapshotStats::default()
        };
        if let State::Mirror(w) = &self.state {
            stats.fallback_reason = notes.reason.map(str::to_string);
            stats.fallback_repos = notes.listed.clone();
            stats.worklist_outcome = Some(w.outcome());
            stats.worklist_error_class = w.error_class();
            stats.worklist_latency_ms = Some(w.latency_ms);
            stats.not_modified = Some(w.not_modified);
            for status in notes.statuses.values() {
                match status {
                    RepoStatus::Ok => stats.repos_ok += 1,
                    RepoStatus::Unknown => stats.repos_unknown += 1,
                    RepoStatus::Backfilling => stats.repos_backfilling += 1,
                    RepoStatus::Error => stats.repos_error += 1,
                }
            }
            stats.oldest_watermark_age_secs = w.oldest_watermark_age_secs(self.now);
            stats.stale_repos = w.stale_repos(self.now);
        }
        stats
    }

    fn lock<'a, T>(&self, m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests;
