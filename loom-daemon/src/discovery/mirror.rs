//! The Mirror tier: one worklist request per tick, conditional on the last
//! ETag (module docs of [`super`]). The cache is one in-memory
//! `(etag, body)`, replaced on every `200`, dropped on restart, never merged
//! with change-stream events and never persisted. It only ever answers a
//! `304`: a failed request does not reuse it, the tick falls to the next tier
//! instead ([`super::fallback`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::snapshot::{RepoSnapshot, RepoStatus};
use super::worklist::{self, Worklist};
pub(super) use crate::forge_mirror::client::Freshness;
use crate::forge_mirror::client::{self, Conditional, MirrorError};

/// The worklist path.
pub const PATH: &str = "/v1/mirror/worklist";

/// The worklist request's deadline. It carries every readable repo, so it is
/// allowed longer than the client's own default ([`client::REQUEST_TIMEOUT`]).
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(20);

/// What one worklist request answered, and how long it took.
pub struct Fetched {
    pub outcome: Result<Conditional, MirrorError>,
    pub latency: Duration,
}

/// Seed a discovery tick from a fixture without requiring callers to know
/// the mirror client's response format.
#[cfg(test)]
pub(crate) fn fixture_tick(body: serde_json::Value, now: DateTime<Utc>) -> super::TickSnapshot {
    super::Discovery::default().begin_mirror_tick_with(
        super::Chain::fleet(super::Mode::Worklist, super::Tier::Gateway),
        now,
        |_| Fetched {
            outcome: Ok(Conditional::Modified { etag: None, body }),
            latency: Duration::ZERO,
        },
    )
}

struct Cached {
    etag: Option<String>,
    worklist: Arc<Worklist>,
}

/// The last good worklist and its ETag, across ticks.
#[derive(Default)]
pub struct MirrorBackend {
    last: Option<Cached>,
}

/// One tick's view of the worklist.
pub struct TickWorklist {
    worklist: Option<Arc<Worklist>>,
    /// Why there is no worklist this tick.
    failure: Option<Failure>,
    pub latency_ms: u64,
    pub not_modified: bool,
    /// `forge.mirror.maxStalenessSecs`, used to classify listing freshness.
    /// A stale listing holds Builder dispatch for that repo.
    /// [`Self::stale_repos`] applies it to the entire worklist, including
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
    /// The request failed, or nothing is cached for a `304`.
    NoWorklist(&'static str),
    /// The worklist omits the repo: the key may not read it.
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

fn request_from(active: &crate::forge_mirror::Active, etag: Option<&str>) -> Fetched {
    let started = Instant::now();
    let outcome = client::get_json_conditional_blocking(active, PATH, etag, REQUEST_DEADLINE);
    Fetched {
        outcome,
        latency: started.elapsed(),
    }
}

fn request(etag: Option<&str>) -> Fetched {
    match crate::forge_mirror::active() {
        None => Fetched {
            outcome: Err(MirrorError::Transport("the mirror is not live".into())),
            latency: Duration::ZERO,
        },
        Some(active) => request_from(&active, etag),
    }
}

impl MirrorBackend {
    /// Make this tick's one request.
    pub fn fetch(&mut self, now: DateTime<Utc>) -> TickWorklist {
        self.fetch_with(now, request)
    }

    /// [`Self::fetch`] against a mirror the caller holds (its own URL and
    /// key), not the process-global one. The cache and its ETag are this
    /// backend's, so a caller keeps one backend per mirror.
    pub fn fetch_from(
        &mut self,
        active: &crate::forge_mirror::Active,
        now: DateTime<Utc>,
    ) -> TickWorklist {
        self.fetch_bounded(now, active.max_staleness, |etag| request_from(active, etag))
    }

    /// [`Self::fetch`] with the request given.
    pub fn fetch_with(
        &mut self,
        now: DateTime<Utc>,
        send: impl FnOnce(Option<&str>) -> Fetched,
    ) -> TickWorklist {
        let max_staleness = crate::forge_mirror::active()
            .map_or(Duration::from_secs(crate::forge_mirror::DEFAULT_MAX_STALENESS_SECS), |a| {
                a.max_staleness
            });
        self.fetch_bounded(now, max_staleness, send)
    }

    fn fetch_bounded(
        &mut self,
        _now: DateTime<Utc>,
        max_staleness: Duration,
        send: impl FnOnce(Option<&str>) -> Fetched,
    ) -> TickWorklist {
        let etag = self.last.as_ref().and_then(|c| c.etag.clone());
        let Fetched { outcome, latency } = send(etag.as_deref());
        let latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
        let mut tick = TickWorklist {
            worklist: None,
            failure: None,
            latency_ms,
            not_modified: false,
            max_staleness,
        };
        let failure = match outcome {
            Ok(Conditional::NotModified) => match &self.last {
                Some(last) => {
                    tick.worklist = Some(last.worklist.clone());
                    tick.not_modified = true;
                    return tick;
                }
                None => Failure {
                    class: "malformed",
                    detail: "worklist answered 304 with nothing cached".to_string(),
                },
            },
            Ok(Conditional::Modified { etag, body }) => match worklist::decode(body) {
                Ok(list) => {
                    let list = Arc::new(list);
                    tick.worklist = Some(list.clone());
                    self.last = Some(Cached {
                        etag,
                        worklist: list,
                    });
                    return tick;
                }
                Err(e) => Failure::of(&e),
            },
            Err(e) => Failure::of(&e),
        };
        log::warn!(
            "discovery: worklist request failed ({}); this tick falls to the next tier",
            failure.detail
        );
        tick.failure = Some(failure);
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
    /// worklist is absent or omits the repo, the repo's `status` is not `ok`,
    /// or its watermark reads [`Freshness::Unknown`] (not known, moved or
    /// deleted, never reconciled, or naming another repo): [`Miss::Unvouched`].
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
        let Some(list) = &self.worklist else {
            return Err(Miss::NoWorklist(self.failure.as_ref().map_or("transport", |f| f.class)));
        };
        let slug = slug.to_ascii_lowercase();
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

    /// The repos the worklist carries (lowercase slugs); empty with no
    /// worklist.
    #[must_use]
    pub fn slugs(&self) -> Vec<String> {
        self.worklist
            .as_ref()
            .map_or_else(Vec::new, |w| w.repos.keys().cloned().collect())
    }

    /// `ok`, `not_modified` or `error`.
    #[must_use]
    pub fn outcome(&self) -> &'static str {
        if self.failure.is_some() {
            "error"
        } else if self.not_modified {
            "not_modified"
        } else {
            "ok"
        }
    }

    #[must_use]
    pub fn error_class(&self) -> Option<&'static str> {
        self.failure.as_ref().map(|f| f.class)
    }

    /// Age of the stalest repo's newest evidence.
    #[must_use]
    pub fn oldest_watermark_age_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        self.worklist
            .as_ref()?
            .repos
            .values()
            .filter_map(|r| r.watermark.as_ref()?.age_secs(now))
            .max()
    }

    /// Worklist repos with no usable event or reconcile time, or whose newest
    /// such time is older than the bound, regardless of status or admission.
    #[must_use]
    pub fn stale_repos(&self, now: DateTime<Utc>) -> usize {
        self.worklist.as_ref().map_or(0, |w| {
            w.repos
                .values()
                .filter(|r| self.stale_evidence(r, now))
                .count()
        })
    }

    fn stale_evidence(&self, repo: &RepoSnapshot, now: DateTime<Utc>) -> bool {
        repo.watermark
            .as_ref()
            .and_then(|m| m.age_secs(now))
            .is_none_or(|age| age > self.max_staleness.as_secs())
    }
}
