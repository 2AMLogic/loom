//! The Mirror tier: worklist requests per tick, each conditional on the last
//! ETag of the exact repos it named (module docs of [`super`]).
//!
//! A worker names the repos its gather will list (`repos=owner/name,…`),
//! at most [`MAX_REPOS_PER_REQUEST`] a request, so a tick's targets are
//! covered by one or more **batches** sent together under one
//! [`REQUEST_DEADLINE`] (#18139). The cache is one in-memory `(etag, body)`
//! per batch, keyed by the exact slugs the request named ([`Identity`]):
//! only a request naming the same repos again may revalidate with that ETag
//! and, on a `304`, reuse that body. A `200` replaces its batch's entry; the
//! cache is dropped when the mirror's origin or key changes and on restart, never merged with change-stream events and
//! never persisted.
//!
//! A failed request reuses nothing: only that batch's repos fall to the next
//! tier ([`super::fallback`]), and the other batches still serve. The
//! captain reads without naming repos ([`MirrorBackend::fetch_all_from`]):
//! its key spans the fleet and it learns its repos from the answer.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::snapshot::{RepoSnapshot, RepoStatus};
use super::worklist::{self, Worklist};
pub(super) use crate::forge_mirror::client::Freshness;
use crate::forge_mirror::client::{self, Conditional, ConditionalGet, MirrorError};

/// The worklist path.
pub const PATH: &str = "/v1/mirror/worklist";

/// The worklist requests' deadline, shared by every batch of a tick. The
/// worklist carries every readable repo, so it is allowed longer than the
/// client's own default ([`client::REQUEST_TIMEOUT`]).
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(20);

/// The most repos one worklist request names (the mirror's limit).
pub const MAX_REPOS_PER_REQUEST: usize = 128;

impl super::Target {
    /// This target with [`Self::off_mirror`] decided.
    #[must_use]
    pub fn checked_for_mirror(mut self) -> Self {
        self.off_mirror = crate::forge_mirror::off_mirror(&self.root_dir, &self.slug);
        self
    }
}

/// What one worklist request answered, and how long it took.
pub struct Fetched {
    pub outcome: Result<Conditional, MirrorError>,
    pub latency: Duration,
}

/// Seed a discovery tick from a fixture without requiring callers to know
/// the mirror client's response format. The tick names the body's repos.
#[cfg(test)]
pub(crate) fn fixture_tick(body: serde_json::Value, now: DateTime<Utc>) -> super::TickSnapshot {
    let targets: Vec<String> = body["repos"]
        .as_object()
        .map(|repos| repos.keys().cloned().collect())
        .unwrap_or_default();
    super::Discovery::default().begin_mirror_tick_with(
        super::Chain::fleet(super::Mode::Worklist, super::Tier::Gateway),
        now,
        &targets,
        |_, _| Fetched {
            outcome: Ok(Conditional::Modified {
                etag: None,
                body: body.clone(),
            }),
            latency: Duration::ZERO,
        },
    )
}

/// What one request named. Two requests with one identity may share a
/// validator and a body; nothing else may (#18139).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Identity {
    /// No `repos`: the mirror answers with every repo the key reads.
    Bare,
    /// Exactly these slugs, lowercase and sorted.
    Repos(Vec<String>),
}

impl Identity {
    fn names(&self, slug: &str) -> bool {
        match self {
            Self::Bare => true,
            Self::Repos(slugs) => slugs.iter().any(|s| s.as_str() == slug),
        }
    }

    fn slugs(&self) -> &[String] {
        match self {
            Self::Bare => &[],
            Self::Repos(slugs) => slugs,
        }
    }

    /// The `repos` query, or `None` for the bare path.
    fn query(&self) -> Option<String> {
        match self {
            Self::Bare => None,
            Self::Repos(slugs) => Some(slugs.join(",")),
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Bare => "the bare worklist".to_string(),
            Self::Repos(slugs) => format!("{} repos", slugs.len()),
        }
    }
}

/// The batches that cover `targets`: the distinct lowercase slugs, sorted,
/// at most [`MAX_REPOS_PER_REQUEST`] each. Empty for no target, which sends
/// no request.
#[must_use]
pub fn batches<T: AsRef<str>>(targets: impl IntoIterator<Item = T>) -> Vec<Identity> {
    let mut slugs: Vec<String> = targets
        .into_iter()
        .map(|t| t.as_ref().to_ascii_lowercase())
        .collect();
    slugs.sort();
    slugs.dedup();
    slugs
        .chunks(MAX_REPOS_PER_REQUEST)
        .map(|chunk| Identity::Repos(chunk.to_vec()))
        .collect()
}

struct Cached {
    etag: Option<String>,
    worklist: Arc<Worklist>,
}

/// The last good worklist and its ETag per batch identity, across ticks. An
/// ETag means something only to the mirror that gave it and for the key it
/// answered, so the cache is emptied when either changes (#18139).
#[derive(Default)]
pub struct MirrorBackend {
    cache: BTreeMap<Identity, Cached>,
    /// The mirror and key `cache` was read with.
    reader: Option<crate::forge_mirror::Active>,
}

/// One request the tick made, and what it answered.
struct Batch {
    identity: Identity,
    /// The body (a `200`, or the cached one a `304` revalidated), or why
    /// there is none.
    answer: Result<Arc<Worklist>, Failure>,
}

/// One tick's view of the worklist.
pub struct TickWorklist {
    batches: Vec<Batch>,
    /// The tick's wait for its worklist: the slowest of its requests, which
    /// go out together.
    pub latency_ms: u64,
    /// Every request answered `304` against a matching cached body.
    pub not_modified: bool,
    /// `forge.mirror.maxStalenessSecs`, used to classify listing freshness.
    /// A stale listing holds Builder dispatch for that repo.
    /// [`Self::stale_repos`] applies it to every answered batch, including
    /// refused repos and those with no evidence timestamp.
    max_staleness: Duration,
}

/// A failed worklist request: its class (the span's `.worklist.error_class`)
/// and its text (logged, never put on a span).
#[derive(Debug, Clone)]
pub struct Failure {
    pub class: &'static str,
    pub detail: String,
}

impl Failure {
    fn of(e: &MirrorError) -> Self {
        let class = match e {
            MirrorError::Transport(_) => "transport",
            MirrorError::Auth(_) => "auth",
            MirrorError::Status(_) => "status",
            MirrorError::Malformed(_) => "malformed",
        };
        Self {
            class,
            detail: e.to_string(),
        }
    }
}

/// Why the worklist could not answer for a repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Miss {
    /// The request that named the repo failed, or nothing is cached for a
    /// `304`.
    NoWorklist(&'static str),
    /// The worklist omits the repo: the key may not read it, or the tick's
    /// requests did not name it (it may not be a `github.com` repo).
    NotInWorklist,
    /// The worklist names the repo with a `status` that is not `ok`.
    Status(RepoStatus),
    /// The mirror cannot vouch for the repo ([`Freshness::Unknown`]): its
    /// `items` may be empty or partial, so they are not the truth.
    Unvouched,
}

impl Miss {
    /// The tick's `fallback_reason` for this miss.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NoWorklist(class) => class,
            Self::NotInWorklist | Self::Status(_) | Self::Unvouched => "repo_status",
        }
    }

    /// The `status` bucket the miss counts under.
    #[must_use]
    pub fn status(&self) -> RepoStatus {
        match self {
            Self::NoWorklist(_) => RepoStatus::Error,
            Self::NotInWorklist | Self::Unvouched => RepoStatus::Unknown,
            Self::Status(s) => *s,
        }
    }
}

fn request(
    active: &crate::forge_mirror::Active,
    gets: Vec<ConditionalGet>,
    deadline: Duration,
) -> Vec<Fetched> {
    let started = Instant::now();
    client::get_json_conditional_all_blocking(active, PATH, gets, deadline)
        .into_iter()
        .map(|outcome| Fetched {
            outcome,
            latency: started.elapsed(),
        })
        .collect()
}

fn default_max_staleness() -> Duration {
    crate::forge_mirror::active()
        .map_or(Duration::from_secs(crate::forge_mirror::DEFAULT_MAX_STALENESS_SECS), |a| {
            a.max_staleness
        })
}

impl MirrorBackend {
    /// The worker tick's requests against the process-global mirror:
    /// `targets` in batches (module docs). With no mirror live, every target
    /// is a transport miss.
    pub fn fetch<T: AsRef<str>>(&mut self, targets: impl IntoIterator<Item = T>) -> TickWorklist {
        let Some(active) = crate::forge_mirror::active() else {
            let asks = batches(targets);
            let answers = asks
                .iter()
                .map(|_| Fetched {
                    outcome: Err(MirrorError::Transport("the mirror is not live".into())),
                    latency: Duration::ZERO,
                })
                .collect();
            return self.collect(asks, answers, default_max_staleness());
        };
        self.fetch_from(&active, targets)
    }

    /// [`Self::fetch`] against a mirror the caller holds (its own URL and
    /// key), not the process-global one. The cache and its ETags hold for one
    /// mirror at a time, so a caller keeps one backend per mirror.
    pub fn fetch_from<T: AsRef<str>>(
        &mut self,
        active: &crate::forge_mirror::Active,
        targets: impl IntoIterator<Item = T>,
    ) -> TickWorklist {
        self.fetch_bounded(active, targets, REQUEST_DEADLINE)
    }

    /// [`Self::fetch_from`] under `deadline`, for a test's short budget.
    #[cfg(test)]
    pub(crate) fn fetch_from_within<T: AsRef<str>>(
        &mut self,
        active: &crate::forge_mirror::Active,
        targets: impl IntoIterator<Item = T>,
        deadline: Duration,
    ) -> TickWorklist {
        self.fetch_bounded(active, targets, deadline)
    }

    fn fetch_bounded<T: AsRef<str>>(
        &mut self,
        active: &crate::forge_mirror::Active,
        targets: impl IntoIterator<Item = T>,
        deadline: Duration,
    ) -> TickWorklist {
        self.read_as(active);
        let asks = batches(targets);
        let gets = asks.iter().map(|id| self.get(id)).collect::<Vec<_>>();
        let answers = request(active, gets, deadline);
        self.collect(asks, answers, active.max_staleness)
    }

    /// The captain's read (#12311): no `repos`, so the mirror answers with
    /// every repo the key reads. Unbatched, and conditional on the ETag of
    /// the last bare read.
    pub fn fetch_all_from(&mut self, active: &crate::forge_mirror::Active) -> TickWorklist {
        self.read_as(active);
        let gets = vec![self.get(&Identity::Bare)];
        let answers = request(active, gets, REQUEST_DEADLINE);
        self.collect(vec![Identity::Bare], answers, active.max_staleness)
    }

    /// [`Self::fetch_from`] with the requests given: `send` answers each
    /// batch, with the ETag it revalidates.
    pub fn fetch_with<T: AsRef<str>>(
        &mut self,
        targets: impl IntoIterator<Item = T>,
        mut send: impl FnMut(&[String], Option<&str>) -> Fetched,
    ) -> TickWorklist {
        let asks = batches(targets);
        let answers = asks
            .iter()
            .map(|id| {
                let etag = self.etag(id);
                send(id.slugs(), etag.as_deref())
            })
            .collect();
        self.collect(asks, answers, default_max_staleness())
    }

    /// [`Self::fetch_all_from`] with the request given.
    pub fn fetch_all_with(&mut self, send: impl FnOnce(Option<&str>) -> Fetched) -> TickWorklist {
        let etag = self.etag(&Identity::Bare);
        let answers = vec![send(etag.as_deref())];
        self.collect(vec![Identity::Bare], answers, default_max_staleness())
    }

    /// Forget what another mirror or key answered before reading `active`.
    fn read_as(&mut self, active: &crate::forge_mirror::Active) {
        if !self.reader.as_ref().is_some_and(|r| r.same_reader(active)) {
            self.cache.clear();
            self.reader = Some(active.clone());
        }
    }

    fn etag(&self, id: &Identity) -> Option<String> {
        self.cache.get(id).and_then(|c| c.etag.clone())
    }

    fn get(&self, id: &Identity) -> ConditionalGet {
        ConditionalGet {
            repos: id.query(),
            etag: self.etag(id),
        }
    }

    /// Fold each answer into the cache and the tick's view, then keep only
    /// the entries these requests revalidate: a batch not asked about again
    /// is dropped, so the cache stays the size of a tick.
    fn collect(
        &mut self,
        asks: Vec<Identity>,
        answers: Vec<Fetched>,
        max_staleness: Duration,
    ) -> TickWorklist {
        let mut tick = TickWorklist {
            batches: Vec::with_capacity(asks.len()),
            latency_ms: 0,
            // Nothing asked nothing; a `304` needs a request.
            not_modified: !asks.is_empty(),
            max_staleness,
        };
        for (identity, Fetched { outcome, latency }) in asks.into_iter().zip(answers) {
            tick.latency_ms = tick
                .latency_ms
                .max(u64::try_from(latency.as_millis()).unwrap_or(u64::MAX));
            let mut not_modified = false;
            let answer = match outcome {
                // A body held without an ETag was not revalidated: the
                // request sent no validator for the `304` to confirm.
                Ok(Conditional::NotModified) => match self.cache.get(&identity) {
                    Some(last) if last.etag.is_some() => {
                        not_modified = true;
                        Ok(last.worklist.clone())
                    }
                    _ => Err(Failure {
                        class: "malformed",
                        detail: format!(
                            "worklist answered 304 for {} with nothing to revalidate",
                            identity.describe()
                        ),
                    }),
                },
                Ok(Conditional::Modified { etag, body }) => match worklist::decode(body) {
                    Ok(list) => {
                        let list = Arc::new(list);
                        self.cache.insert(
                            identity.clone(),
                            Cached {
                                etag,
                                worklist: list.clone(),
                            },
                        );
                        Ok(list)
                    }
                    Err(e) => Err(Failure::of(&e)),
                },
                Err(e) => Err(Failure::of(&e)),
            };
            if let Err(failure) = &answer {
                log::warn!(
                    "discovery: worklist request for {} failed ({}); its repos fall to the next tier",
                    identity.describe(),
                    failure.detail
                );
            }
            tick.not_modified &= not_modified;
            tick.batches.push(Batch { identity, answer });
        }
        self.cache
            .retain(|id, _| tick.batches.iter().any(|b| &b.identity == id));
        tick
    }
}

impl TickWorklist {
    /// One repo's snapshot from the worklist.
    ///
    /// A stale repo (known and reconciled, evidence older than the bound) is
    /// still served; one the mirror cannot vouch for at all is not.
    ///
    /// # Errors
    ///
    /// [`Miss`]: the caller falls to the next tier for this repo alone. The
    /// request that named the repo failed or nothing is cached for its `304`
    /// ([`Miss::NoWorklist`]), no request named it or the answer omits it
    /// ([`Miss::NotInWorklist`]), its `status` is not `ok`, or its watermark
    /// reads [`Freshness::Unknown`] (not known, moved or deleted, never
    /// reconciled, or naming another repo): [`Miss::Unvouched`].
    pub fn repo(&self, slug: &str, now: DateTime<Utc>) -> Result<Arc<RepoSnapshot>, Miss> {
        self.repo_with_freshness(slug, now).map(|(repo, _)| repo)
    }

    /// Discovery can still use stale rows. The step draw also needs to know
    /// whether this repository's watermark vouches for its current PR heads.
    pub(super) fn repo_with_freshness(
        &self,
        slug: &str,
        now: DateTime<Utc>,
    ) -> Result<(Arc<RepoSnapshot>, Freshness), Miss> {
        let slug = slug.to_ascii_lowercase();
        let Some(batch) = self.batches.iter().find(|b| b.identity.names(&slug)) else {
            return Err(Miss::NotInWorklist);
        };
        let list = match &batch.answer {
            Ok(list) => list,
            Err(failure) => return Err(Miss::NoWorklist(failure.class)),
        };
        let repo = list.repos.get(&slug).ok_or(Miss::NotInWorklist)?;
        let freshness = list
            .marks
            .get(&slug)
            .map_or(Freshness::Unknown, |m| m.freshness(&slug, self.max_staleness, now));
        let freshness = match freshness {
            Freshness::Unknown => return Err(Miss::Unvouched),
            Freshness::Fresh if self.stale_evidence(repo, now) => Freshness::Stale,
            other => other,
        };
        match repo.status {
            RepoStatus::Ok => Ok((repo.clone(), freshness)),
            other => Err(Miss::Status(other)),
        }
    }

    /// Every repo the answered requests carry (lowercase slugs); empty with
    /// no worklist.
    #[must_use]
    pub fn slugs(&self) -> Vec<String> {
        self.lists()
            .flat_map(|w| w.repos.keys().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn lists(&self) -> impl Iterator<Item = &Arc<Worklist>> {
        self.batches.iter().filter_map(|b| b.answer.as_ref().ok())
    }

    /// `ok`, `not_modified` or `error`: `error` when any request failed,
    /// `not_modified` only when every request answered `304` against a
    /// matching cached body.
    #[must_use]
    pub fn outcome(&self) -> &'static str {
        if self.batches.iter().any(|b| b.answer.is_err()) {
            "error"
        } else if self.not_modified {
            "not_modified"
        } else {
            "ok"
        }
    }

    /// The class of the first failed request, in batch order.
    #[must_use]
    pub fn error_class(&self) -> Option<&'static str> {
        self.batches
            .iter()
            .find_map(|b| b.answer.as_ref().err().map(|f| f.class))
    }

    /// Age of the stalest repo's newest evidence, across every answered
    /// request.
    #[must_use]
    pub fn oldest_watermark_age_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        self.lists()
            .flat_map(|w| w.repos.values())
            .filter_map(|r| r.watermark.as_ref()?.age_secs(now))
            .max()
    }

    /// Worklist repos with no usable event or reconcile time, or whose newest
    /// such time is older than the bound, regardless of status or admission,
    /// across every answered request.
    #[must_use]
    pub fn stale_repos(&self, now: DateTime<Utc>) -> usize {
        self.lists()
            .flat_map(|w| w.repos.values())
            .filter(|r| self.stale_evidence(r, now))
            .count()
    }

    fn stale_evidence(&self, repo: &RepoSnapshot, now: DateTime<Utc>) -> bool {
        repo.watermark
            .as_ref()
            .and_then(|m| m.age_secs(now))
            .is_none_or(|age| age > self.max_staleness.as_secs())
    }
}
