//! The pool's side of the fleet's API-key exchange (#16597, part of #16563):
//! a host **publishes** what its automatic writers saw of a fleet-shared key,
//! and **honours** what the other hosts saw before it chooses a key.
//!
//! An exhaustion mark lives in a per-host file, so before this module every
//! host learned of an exhausted shared key for itself, one failed launch at a
//! time. The captain's exchange ([`crate::fleet_dispatch::key_marks`], #16596)
//! is where a host that learned it publishes the observation, and where the
//! next host reads it back on demand, before it launches.
//!
//! # What travels
//!
//! Only the host's **shared machine-level pool** takes part ([`Link`]): its
//! accounts are the fleet's, named alike on every host. A per-repo pool's
//! marks are that repo's own and never leave the host, and an account of the
//! same name in one is a different key. On the wire is a
//! [`KeyObservation`]: provider, account label, optional model class, kind,
//! the absolute reset and the instant the reporter saw the provider's answer
//! — never a reason, a response body or key material.
//!
//! # What a reader does with it
//!
//! Three rules, each the local pool's own ([`super::bad_marks`]):
//!
//! * **A failure holds as a mark would.** An account-wide observation holds
//!   every class and a class-scoped one holds only that class
//!   ([`bad_marks::failure_covers`]) — until its reset, at which instant the
//!   key is eligible again ([`Snapshot::hold`]).
//! * **A recovery releases, by when it was seen.** A host whose proxy sees the
//!   provider accept a request drops the automatic marks that success proves
//!   over ([`recovered`]) and publishes one recovery per scope it speaks for.
//!   A peer's recovery, read back, drops the same marks on every host that
//!   still holds them, the originating one included ([`reconcile`]). An
//!   operator's hold, a disabled account and the per-host concurrency cap are
//!   the host's own and are never touched.
//! * **Older evidence loses.** A failure seen before a release does not hold
//!   the account, and automatic evidence a writer re-reads after the release
//!   is refused ([`bad_marks::MarkWrite::Superseded`]). A delayed delivery —
//!   a stale launch log, a replayed report, a request the provider admitted
//!   before it refused a later one — keeps its original place.
//!
//! # Fail open, to the local rules
//!
//! Every failure of the exchange leaves the host exactly where it was before
//! the exchange existed: it enforces its own marks and chooses among the rest.
//! A publication that fails leaves the local mark in force. A read that is
//! unavailable, malformed, times out or reaches a captain predating the
//! exchange (`404`) adds no holds ([`Snapshot::fetch`]). Nothing here can
//! *free* an account the local pool withholds.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::fleet_dispatch::client::{self, CallError, CallFacts};
use crate::fleet_dispatch::proto::{
    KeyMarkKind, KeyMarksReadRequest, KeyMarksReadResponse, KeyMarksRequest, KeyMarksResponse,
    KeyObservation, ReportedObservation, KEY_MARKS_PATH, KEY_MARKS_READ_PATH,
};
use crate::fleet_dispatch::worker;

use super::bad_marks::{self, BadMark, Release, ReleaseOutcome};
use super::classify::Classification;
use super::paths::{resolve_provider_root, PoolReadError};

/// The captain a host exchanges key observations with (#16596): its URL and
/// this host's roster name, which every report is attributed to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captain {
    /// `fleetDispatch.url`.
    pub url: String,
    /// This host's `host_id`.
    pub host_id: String,
}

impl Captain {
    /// The captain declared for the host `workspace` is on
    /// (`fleetDispatch.enabled` and `fleetDispatch.url` in the effective
    /// config, #12493), or `None` when the host is not in fleet mode.
    #[must_use]
    pub fn resolve(workspace: &Path) -> Option<Self> {
        let url = worker::host_endpoint(workspace)?;
        Some(Self {
            url,
            host_id: crate::host_identity::host_identity(),
        })
    }
}

/// How one pool root takes part in the fleet exchange (#16597).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Link {
    /// A per-repo pool: its marks are this host's own and never travel.
    #[default]
    Local,
    /// The host's shared machine-level pool — the fleet's keys, named alike on
    /// every host. The captain is `None` when this host is not in fleet mode,
    /// which leaves the pool exactly where it was before the exchange.
    Shared(Option<Captain>),
}

impl Link {
    /// The link of `root`, one of `workspace`'s pool roots: signals travel
    /// only out of the shared pool, and only to a declared captain.
    #[must_use]
    pub fn for_root(workspace: &Path, root: &Path) -> Self {
        // `resolve_provider_root` hands back a root verbatim from
        // `pool_roots`, so the shared root compares equal to itself.
        let shared = super::paths::shared_api_keys_dir().is_some_and(|shared| shared == root);
        if !shared {
            return Self::Local;
        }
        Self::Shared(Captain::resolve(workspace))
    }

    /// The captain signals travel over this link to, when they travel at all.
    #[must_use]
    pub fn captain(&self) -> Option<&Captain> {
        match self {
            Self::Local => None,
            Self::Shared(captain) => captain.as_ref(),
        }
    }
}

/// The pool a launch's account was selected from: where its files are, the
/// workspace whose config caps it, and how it takes part in the fleet
/// exchange. Resolved once, by the caller that holds the workspace, and
/// carried to everything that later marks, releases or selects the account —
/// so each of them speaks about the pool the key really came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    /// The workspace whose effective pool and config apply.
    pub workspace: PathBuf,
    /// The provider's resolved pool root.
    pub root: PathBuf,
    /// Whether, and where, this pool's signals travel.
    pub link: Link,
}

impl Site {
    /// Resolve `provider`'s pool for `workspace` (per-repo first, then the
    /// shared pool — see [`resolve_provider_root`]).
    ///
    /// # Errors
    /// [`PoolReadError`] when a pool root exists but cannot be read.
    pub fn resolve(workspace: &Path, provider: &str) -> Result<Self, PoolReadError> {
        let root = resolve_provider_root(workspace, provider)?;
        Ok(Self {
            workspace: workspace.to_path_buf(),
            link: Link::for_root(workspace, &root),
            root,
        })
    }
}

/// The `credentialPool` value for a per-repo pool in the launch record.
pub const ORIGIN_WORKSPACE: &str = "workspace";
/// The `credentialPool` value for the shared machine-level pool.
pub const ORIGIN_SHARED: &str = "shared";

impl Site {
    /// Which pool this site is, as the launch record names it
    /// (`credentialPool`): [`ORIGIN_SHARED`] or [`ORIGIN_WORKSPACE`].
    #[must_use]
    pub fn origin(&self) -> &'static str {
        match self.link {
            Link::Local => ORIGIN_WORKSPACE,
            Link::Shared(_) => ORIGIN_SHARED,
        }
    }

    /// The pool a launch's account was selected from, as its record named it
    /// (#16597). Unlike [`Self::resolve`] this never re-derives the pool from
    /// what is registered *now*: a local account removed since the launch
    /// must not turn its retained failure into a mark on a shared key of the
    /// same name.
    ///
    /// `origin` is the record's `credentialPool`. A record without one
    /// predates the field and cannot say which pool it chose, so it resolves
    /// as before — unless `account` is registered in more than one pool, in
    /// which case it is refused as ambiguous rather than guessed.
    ///
    /// # Errors
    /// A message naming why no single pool can be named.
    pub fn for_origin(
        workspace: &Path,
        provider: &str,
        account: &str,
        origin: Option<&str>,
    ) -> Result<Self, String> {
        let root = match origin {
            Some(ORIGIN_WORKSPACE) => super::paths::per_repo_api_keys_dir(workspace),
            Some(ORIGIN_SHARED) => super::paths::shared_api_keys_dir()
                .ok_or_else(|| "the shared API-key pool is no longer enabled".to_string())?,
            Some(other) => return Err(format!("unknown credential pool {other:?}")),
            None => {
                let holding = super::paths::pool_roots(workspace)
                    .into_iter()
                    .filter(|root| {
                        super::paths::list_account_files(&super::paths::provider_dir(
                            root, provider,
                        ))
                        .is_ok_and(|files| {
                            files.iter().any(|file| {
                                file.file_stem().and_then(|stem| stem.to_str()) == Some(account)
                            })
                        })
                    })
                    .count();
                if holding > 1 {
                    return Err(format!(
                        "the launch record names no pool and {provider}/{account} is registered \
                         in more than one"
                    ));
                }
                return Self::resolve(workspace, provider).map_err(|e| e.to_string());
            }
        };
        Ok(Self {
            workspace: workspace.to_path_buf(),
            link: Link::for_root(workspace, &root),
            root,
        })
    }
}

/// The captain's live observations, as one host read them (#16596).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub observations: Vec<ReportedObservation>,
}

impl Snapshot {
    /// Read the fleet's observations on demand (#16596), bounded by the
    /// client's call deadline.
    ///
    /// # Errors
    /// [`CallError`] for anything but a well-formed 2xx answer. A caller falls
    /// back to its local rules on every one of them: an unreachable captain, a
    /// missed deadline, a malformed body, and a captain from before the
    /// exchange, which answers `404` rather than an empty fleet.
    pub fn read(captain: &Captain) -> Result<Self, CallError> {
        let started = Instant::now();
        let answer = client::read_key_marks(
            &captain.url,
            &KeyMarksReadRequest {
                host_id: captain.host_id.clone(),
            },
        );
        let mut facts = CallFacts {
            endpoint: KEY_MARKS_READ_PATH,
            ..CallFacts::default()
        };
        finish(&mut facts, started, answer.as_ref(), |response: &KeyMarksReadResponse| {
            response.server_epoch.as_str()
        });
        client::record(&facts);
        answer.map(|response| Self {
            observations: response.observations,
        })
    }

    /// [`Self::read`] over `link`, when signals travel: an empty snapshot —
    /// no holds, nothing to reconcile — for a local pool, a host without a
    /// captain, and any read that failed. A failed read is logged once, here.
    #[must_use]
    pub fn fetch(link: &Link) -> Self {
        let Some(captain) = link.captain() else {
            return Self::default();
        };
        match Self::read(captain) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                log::info!(
                    "api-keys pool: could not read the fleet's key observations from the \
                     captain ({error}); choosing by this host's own marks"
                );
                Self::default()
            }
        }
    }

    /// The fleet failure that holds `provider/account` for `model_class` at
    /// `now` (#16597), if any: live until its reset, speaking for the class
    /// asked about ([`bad_marks::failure_covers`]), and not released — by a
    /// recovery in this snapshot or by one of the caller's local `releases` —
    /// after it was seen.
    #[must_use]
    pub fn hold<'a>(
        &'a self,
        provider: &str,
        account: &str,
        model_class: Option<&str>,
        now: u64,
        releases: &[Release],
    ) -> Option<&'a ReportedObservation> {
        let asked = model_class.and_then(bad_marks::normalize_model_class);
        self.observations.iter().find(|observation| {
            observation.provider == provider
                && observation.account == account
                && observation
                    .resets_at
                    .is_some_and(|resets_at| resets_at > now)
                && bad_marks::failure_covers(observation.model_class.as_deref(), asked.as_deref())
                && self.recovered_at(
                    provider,
                    account,
                    observation.model_class.as_deref(),
                    releases,
                ) <= observation.observed_at
        })
    }

    /// The newest instant the key is known usable again on `scope`: the
    /// latest recovery here or in `releases` that speaks for it. Zero when
    /// nothing does.
    fn recovered_at(
        &self,
        provider: &str,
        account: &str,
        scope: Option<&str>,
        releases: &[Release],
    ) -> u64 {
        self.observations
            .iter()
            .filter(|observation| {
                observation.kind == KeyMarkKind::Recovered
                    && observation.provider == provider
                    && observation.account == account
                    && bad_marks::recovery_covers(observation.model_class.as_deref(), scope)
            })
            .map(|observation| observation.observed_at)
            .chain(
                releases
                    .iter()
                    .filter(|release| {
                        release.name == account
                            && bad_marks::recovery_covers(release.model_class.as_deref(), scope)
                    })
                    .map(|release| release.released_at),
            )
            .max()
            .unwrap_or(0)
    }
}

/// Whether the publisher waits for the captain's acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Block until the captain answers or the call's deadline passes, for a
    /// publisher already on a blocking thread.
    Awaited,
    /// Hand the call to the HTTP bridge and return at once, for a publisher on
    /// a path that must not stall on the captain (the daemon's reaper and role
    /// ticks). The outcome is logged when it arrives.
    Detached,
}

/// Publish `observations` and wait for the acknowledgement (#16596): once it
/// arrives, another host's read can see what was accepted.
///
/// # Errors
/// [`CallError`]; `Status(400)` is a report the captain refused whole.
pub fn publish(
    captain: &Captain,
    observations: Vec<KeyObservation>,
) -> Result<KeyMarksResponse, CallError> {
    let started = Instant::now();
    let answer = client::publish_key_marks(
        &captain.url,
        &KeyMarksRequest {
            host_id: captain.host_id.clone(),
            observations,
        },
    );
    let mut facts = CallFacts {
        endpoint: KEY_MARKS_PATH,
        ..CallFacts::default()
    };
    finish(&mut facts, started, answer.as_ref(), |response: &KeyMarksResponse| {
        response.server_epoch.as_str()
    });
    client::record(&facts);
    answer
}

/// [`publish`] without waiting: `done` gets the answer on the bridge runtime.
pub fn publish_detached(
    captain: &Captain,
    observations: Vec<KeyObservation>,
    done: impl FnOnce(Result<KeyMarksResponse, CallError>) + Send + 'static,
) {
    let started = Instant::now();
    let facts = CallFacts {
        endpoint: KEY_MARKS_PATH,
        ..CallFacts::default()
    };
    client::post_detached(
        &captain.url,
        KEY_MARKS_PATH,
        KeyMarksRequest {
            host_id: captain.host_id.clone(),
            observations,
        },
        move |answer, latency| {
            let mut facts = CallFacts { latency, ..facts };
            finish(&mut facts, started, answer.as_ref(), |response: &KeyMarksResponse| {
                response.server_epoch.as_str()
            });
            client::record(&facts);
            done(answer);
        },
    );
}

/// Complete `facts` from `answer`: the `loom.fleet_dispatch.call` shape every
/// worker call records, with the outcome on both sides.
fn finish<T>(
    facts: &mut CallFacts,
    started: Instant,
    answer: Result<&T, &CallError>,
    epoch: impl FnOnce(&T) -> &str,
) {
    facts.latency = started.elapsed();
    match answer {
        Ok(response) => {
            facts.status = Some(200);
            facts.result = client::RESULT_OK;
            facts.server_epoch = Some(epoch(response).to_string());
        }
        Err(error) => {
            facts.status = error.status();
            facts.result = client::RESULT_ERROR;
            facts.reason = Some(error.token().to_string());
        }
    }
}

/// Tell the fleet about locally committed automatic refusal evidence for
/// `provider` (#16597). A no-op unless the pool is fleet-shared and this host
/// has a captain.
///
/// The observation is the mark's own — scope, deadline and the instant its
/// answer was seen — so the captain orders it by evidence, not arrival
/// (#16596). Z.ai also reports responses covered by a longer local hold
/// because a delayed recovery can clear only the older evidence. A failed
/// publication leaves the local hold in force.
pub fn publish_mark(
    site: &Site,
    provider: &str,
    mark: &BadMark,
    classification: Classification,
    delivery: Delivery,
) {
    let Some(kind) = kind_of(classification) else {
        return;
    };
    let (Some(observed_at), Some(resets_at)) = (mark.observed_at, mark.resets_at) else {
        return;
    };
    report(
        site,
        &format!("{} mark", label(kind)),
        format!("{provider}/{}{}", mark.name, mark.class_suffix()),
        vec![KeyObservation {
            provider: provider.to_string(),
            account: mark.name.clone(),
            model_class: mark.model_class.clone(),
            kind,
            resets_at: Some(resets_at),
            observed_at,
        }],
        delivery,
    );
}

/// A provider accepted a request on `provider/account`, running `model_class`,
/// at `observed_at` (#16597): let this host's matching automatic marks go and
/// tell the fleet.
///
/// `model_class` is the class the request ran on; `None` when the launch names
/// none, which speaks only for the account as a whole. `observed_at` is when
/// the provider *admitted* the request, not when it finished — the evidence is
/// the acceptance. What is released is [`bad_marks::release_for_class`]'s; the
/// fleet then hears one recovery per scope the success speaks for, so a peer's
/// class-scoped failure and an account-wide one both clear.
///
/// A recovery is published when the release dropped something, or when the
/// fleet holds a failure of the key — another host's — that this success proves
/// over. Only when the pool is fleet-shared: an unrelated success, on a key
/// nobody holds, is not news.
///
/// # Errors
/// As [`bad_marks::release_for_class`]: then nothing was released or
/// published.
pub fn recovered(
    site: &Site,
    provider: &str,
    account: &str,
    model_class: Option<&str>,
    observed_at: u64,
) -> Result<ReleaseOutcome, String> {
    let outcome =
        bad_marks::release_for_class(&site.root, provider, account, model_class, observed_at)?;
    Ok(report_recovery(site, provider, account, model_class, observed_at, outcome))
}

/// Local evidence is durable before the reply. Fleet delivery can wait
/// until the proxy has finished forwarding it.
pub(crate) struct PendingZaiResponse {
    site: Site,
    prepared: bad_marks::PreparedResponse,
}

impl PendingZaiResponse {
    pub(crate) fn finish(self) -> Result<(), String> {
        let applied = match self.prepared {
            bad_marks::PreparedResponse::Staged(id) => {
                bad_marks::apply_proxy_response(&self.site.root, id)?
            }
            bad_marks::PreparedResponse::Committed(applied) => applied,
        };
        if let Some(applied) = applied {
            report_zai_response(&self.site.root, Some(&self.site), applied);
        }
        Ok(())
    }
}

pub(crate) fn prepare_zai_proxy_response(
    site: &Site,
    account: &str,
    generation: uuid::Uuid,
    class: Option<&str>,
    response: bad_marks::ZaiResponse,
) -> Result<PendingZaiResponse, String> {
    let prepared = bad_marks::prepare_proxy_response(site, account, generation, class, response)?;
    Ok(PendingZaiResponse {
        site: site.clone(),
        prepared,
    })
}

pub(super) fn replay_zai_responses(site: &Site) {
    match bad_marks::replay_responses(&site.root) {
        Ok(responses) => publish_zai_replays(&site.root, Some(site), responses),
        Err(error) => log::warn!("api-keys pool: could not replay Z.ai responses: {error}"),
    }
}

pub(super) fn publish_zai_replays(
    root: &Path,
    site: Option<&Site>,
    responses: Vec<bad_marks::AppliedResponse>,
) {
    if responses.is_empty() {
        return;
    }
    // The reaper can hold the sweep registry mutex here. Move peer lookups
    // and publications off that thread and keep each batch in order.
    if let Some(runtime) = crate::http_bridge::runtime() {
        let root = root.to_owned();
        let site = site.cloned();
        runtime.spawn_blocking(move || {
            for observation in responses {
                report_zai_response(&root, site.as_ref(), observation);
            }
        });
    } else {
        log::warn!("api-keys pool: HTTP bridge unavailable for Z.ai replay reports");
    }
}

fn report_zai_response(root: &Path, site: Option<&Site>, observation: bad_marks::AppliedResponse) {
    // A shared pool can serve several workspaces with different captains.
    // Keep publication tied to the workspace that observed the response.
    let origin;
    let site = if let Some(site) = site.filter(|site| site.workspace == observation.workspace) {
        site
    } else {
        origin = Site {
            link: Link::for_root(&observation.workspace, root),
            workspace: observation.workspace,
            root: root.to_owned(),
        };
        &origin
    };
    if let Some((observed_at, outcome)) = observation.recovery {
        report_recovery(
            site,
            "zai",
            &observation.account,
            observation.class.as_deref(),
            observed_at,
            outcome,
        );
    }
    for (kind, mark) in observation.reports {
        publish_mark(site, "zai", &mark, kind, Delivery::Awaited);
    }
}

fn report_recovery(
    site: &Site,
    provider: &str,
    account: &str,
    model_class: Option<&str>,
    observed_at: u64,
    outcome: ReleaseOutcome,
) -> ReleaseOutcome {
    let class = model_class.and_then(bad_marks::normalize_model_class);
    match &outcome {
        ReleaseOutcome::Cleared(marks) => {
            log::info!(
                "api-keys pool: released {provider}/{account}: {} automatic mark(s), a request \
                 having been admitted at {observed_at}",
                marks.len()
            );
            announce_recovery(site, provider, account, class.as_deref(), observed_at);
        }
        // A peer can hold older evidence, including when a newer local
        // refusal survives this success. The captain orders each recovery
        // against the existing failure for that scope.
        ReleaseOutcome::Unmarked | ReleaseOutcome::Outlived => {
            if peer_failure_proven_over(site, provider, account, class.as_deref(), observed_at) {
                announce_recovery(site, provider, account, class.as_deref(), observed_at);
            }
        }
    }
    outcome
}

/// Publish one recovery per scope a success on `class` speaks for.
fn announce_recovery(
    site: &Site,
    provider: &str,
    account: &str,
    class: Option<&str>,
    observed_at: u64,
) {
    let scopes = std::iter::once(None).chain(class.map(|c| Some(c.to_string())));
    let observations: Vec<KeyObservation> = scopes
        .map(|model_class| KeyObservation {
            provider: provider.to_string(),
            account: account.to_string(),
            model_class,
            kind: KeyMarkKind::Recovered,
            resets_at: None,
            observed_at,
        })
        .collect();
    report(
        site,
        "recovery",
        format!("{provider}/{account}"),
        observations,
        Delivery::Awaited,
    );
}

/// Whether the fleet holds a live failure of `provider/account` that a success
/// on `class` seen at `observed_at` proves over, and no recovery after it has
/// already. Reads the captain, so only when the pool has one.
fn peer_failure_proven_over(
    site: &Site,
    provider: &str,
    account: &str,
    class: Option<&str>,
    observed_at: u64,
) -> bool {
    if site.link.captain().is_none() {
        return false;
    }
    let snapshot = Snapshot::fetch(&site.link);
    let releases = bad_marks::read_releases(&site.root, provider).unwrap_or_default();
    let now = bad_marks::epoch_now();
    snapshot.observations.iter().any(|failure| {
        failure.kind != KeyMarkKind::Recovered
            && failure.provider == provider
            && failure.account == account
            && failure.resets_at.is_some_and(|resets_at| resets_at > now)
            && failure.observed_at < observed_at
            && bad_marks::recovery_covers(class, failure.model_class.as_deref())
            && snapshot.recovered_at(provider, account, failure.model_class.as_deref(), &releases)
                <= failure.observed_at
    })
}

/// Bring `provider`'s automatic marks in this pool in line with `snapshot`
/// (#16597): every recovery the fleet reports that proves one of them over
/// releases it here too, the originating host included.
///
/// A host that marked a key and then saw nothing more would hold it until its
/// reset while the rest of the fleet, having read a peer's recovery, had moved
/// on. Reading is the moment to let go: this runs before selection lists the
/// pool, so what it releases is what selection sees. Errors are logged and
/// leave the mark in force, and a snapshot with nothing to say costs no write.
pub fn reconcile(site: &Site, provider: &str, snapshot: &Snapshot) {
    if snapshot.observations.is_empty() {
        return;
    }
    let Ok(marks) = bad_marks::read_marks(&site.root, provider) else {
        return;
    };
    if !marks.iter().any(BadMark::is_automatic) {
        return;
    }
    let recoveries = snapshot.observations.iter().filter(|observation| {
        observation.kind == KeyMarkKind::Recovered && observation.provider == provider
    });
    for observation in recoveries {
        let proves = marks.iter().any(|mark| {
            mark.released_by(
                &observation.account,
                observation.model_class.as_deref(),
                observation.observed_at,
            )
        });
        if !proves {
            continue;
        }
        match bad_marks::release_for_class(
            &site.root,
            provider,
            &observation.account,
            observation.model_class.as_deref(),
            observation.observed_at,
        ) {
            Ok(ReleaseOutcome::Cleared(released)) => log::info!(
                "api-keys pool: released {provider}/{}: {} automatic mark(s), after host {} \
                 reported the key recovered at {}",
                observation.account,
                released.len(),
                observation.reported_by,
                observation.observed_at
            ),
            // Another writer released it first, between the read above and
            // the locked one: the outcome this function is for.
            Ok(ReleaseOutcome::Outlived | ReleaseOutcome::Unmarked) => {}
            Err(error) => log::warn!(
                "api-keys pool: could not release {provider}/{} after host {} reported it \
                 recovered ({error}); it stays held on this host",
                observation.account,
                observation.reported_by
            ),
        }
    }
}

/// Report `observations` about `what` of `scope` to `site`'s captain, and log
/// the outcome either way.
fn report(
    site: &Site,
    what: &str,
    scope: String,
    observations: Vec<KeyObservation>,
    delivery: Delivery,
) {
    let Some(captain) = site.link.captain() else {
        return;
    };
    match delivery {
        Delivery::Awaited => said(&captain.url, what, &scope, &publish(captain, observations)),
        Delivery::Detached => {
            let (url, what) = (captain.url.clone(), what.to_string());
            publish_detached(captain, observations, move |answer| {
                said(&url, &what, &scope, &answer)
            });
        }
    }
}

fn said(url: &str, what: &str, scope: &str, answer: &Result<KeyMarksResponse, CallError>) {
    match answer {
        Ok(response) => log::info!(
            "api-keys pool: told the captain ({url}) of the {what} of {scope}: {} accepted, {} \
             discarded",
            response.accepted,
            response.discarded
        ),
        Err(error) => log::warn!(
            "api-keys pool: could not tell the captain ({url}) of the {what} of {scope} \
             ({error}); it holds on this host only"
        ),
    }
}

/// The fleet's name for a classification, when it is one that marks.
fn kind_of(classification: Classification) -> Option<KeyMarkKind> {
    match classification {
        Classification::Exhausted => Some(KeyMarkKind::Exhausted),
        Classification::RateLimited => Some(KeyMarkKind::RateLimited),
        Classification::CredentialFailure => None,
    }
}

/// A failure's own label, as the classification that produced it would print
/// it (`exhausted`, `rate-limited`).
#[must_use]
pub fn label(kind: KeyMarkKind) -> &'static str {
    match kind {
        KeyMarkKind::Exhausted => "exhausted",
        KeyMarkKind::RateLimited => "rate-limited",
        KeyMarkKind::Recovered => "recovered",
    }
}

#[cfg(test)]
#[path = "fleet_tests.rs"]
mod tests;
