//! The captain's HTTP listener (#12449): `loom-daemon fleet-dispatch serve`.
//!
//! Hand-rolled HTTP/1.1 over [`tokio::net::TcpListener`], in the style of
//! [`crate::serve`]: one request per connection, `Connection: close`, no
//! framework. In order, per connection:
//!
//! 1. a connection cap ([`Options::max_connections`]): over it, `503` at once;
//! 2. **identity before anything is read**: the remote address goes through
//!    [`Identity::whois`] and the node through the roster
//!    ([`Roster::host_for`]). Not a tailnet peer, or a node no dispatcher
//!    entry names: `403`. The identity backend down: `503` (a worker fails
//!    open on it);
//! 3. the request head, under a timeout and a size cap; `POST` to a known
//!    path only (`404` / `405`), a `Content-Length` (`411`) no larger than
//!    [`MAX_BODY_BYTES`] (`413`);
//! 4. the body, under the same timeout, parsed strictly (`400`); the body's
//!    `host_id` must be the caller's mapped host (`403`);
//! 5. the table answers ([`Server::handle`]), and one
//!    `loom.fleet_dispatch.call` span records the call.
//!
//! Every response, error or not, carries `server_epoch`. Nothing panics on a
//! malformed request; a bad connection ends that connection only.
//!
//! State is soft ([`super::table`]): nothing is persisted but the no-verdict
//! ledger ([`super::no_verdict`], #18047), and a new process
//! takes a new epoch and a grace window. [`spawn_maintenance`] expires rows
//! and flushes counters on [`Options::sweep_interval`], and reloads the
//! roster from its [`RosterSource`] on [`Options::roster_reload`], keeping the
//! last good roster when a reload fails. A captain built with a burst
//! scheduler ([`Server::with_burst_scheduler`], #17559) also runs the store's
//! burst calendar on each sweep, and re-reads its definition on each reload.
//!
//! The fleet-wide write hold ([`super::write_hold`], #17575) is soft state
//! too, beside the table: a `refuse` whose token is `content_creation_blocked`
//! arms it, and while it stands every `claim` is refused `write_held` and
//! `next` answers empty — until its time passes, one claim goes through as
//! the probe, and that probe's `refuse` or `release` ends it.
//!
//! The content-creation budget ([`super::write_budget`], #17578) sits behind
//! the same gate ([`super::write_gate`]): every claim spends one of its
//! writer identity's permits on its lease comment, and is refused
//! `write_queued` with `retry_after_s` when none is free; a direct write
//! asks for its own on `/v1/write-permit`. With the store's pacing off
//! (#17602) no permit is ever refused for want of a budget, and the hold
//! alone gates, grants still named.
//!
//! A claim that can start without its lease comment (#17576: a merge, a
//! review or a fix, by the operator's `defer-write` ruling) asks `defer_lease`
//! and is granted through a closed gate with `lease_deferred`: it spends no
//! permit and writes nothing, and the worker writes the comment afterwards
//! through `/v1/write-permit`. `next` offers such steps the same way while
//! the gate stands. Every other claim — a Builder's, whose label flip is
//! idempotent and whose lease comment is its only mutex — is gated as before.
//!
//! A reader may ask the record directly (#18047): `POST /v1/held` answers
//! who the table holds for one item, and whether the captain is still in its
//! grace window. It is the first step of the operator's option (a) — the
//! readers of lease comments move to the captain's record before a switch
//! stops the comments in fleet mode — and on its own it changes no claim.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::discovery::mirror::TickWorklist;
use crate::fleet_burst::scheduler::Scheduler;
use crate::install_compat::Version;

use super::filing_slot::{ExpiredFiling, FilingSlot, LockDecision, UnlockOutcome};
use super::identity::{Identity, IdentityError};
use super::key_marks::Exchange;
use super::no_verdict;
use super::proto::{
    defers_lease, AckResponse, Assignment, BurstState, ClaimRequest, ClaimResponse, ErrorResponse,
    FilingLockRequest, FilingLockResponse, FilingUnlockRequest, HeartbeatRequest,
    HeartbeatResponse, HeldRequest, HeldResponse, HeldState, KeyMarksReadRequest,
    KeyMarksReadResponse, KeyMarksRequest, KeyMarksResponse, NextRequest, NextResponse,
    NoVerdictClearRequest, NoVerdictClearResponse, NoVerdictPass, NoVerdictReadRequest,
    NoVerdictReadResponse, NoVerdictRequest, ParkEndedRequest, RefusalReason, RefuseRequest,
    ReleaseRequest, RolePassDoneRequest, RolePassRequest, RolePassResponse, TokensRefreshRequest,
    TokensRefreshResponse, WritePermitRequest, WritePermitResponse, CLAIM_PATH, FILING_LOCK_PATH,
    FILING_UNLOCK_PATH, HEARTBEAT_PATH, HELD_PATH, KEY_MARKS_PATH, KEY_MARKS_READ_PATH,
    MAX_HOLDER_LEN, NEXT_PATH, NO_VERDICT_CLEAR_PATH, NO_VERDICT_PATH, NO_VERDICT_READ_PATH,
    PARK_ENDED_PATH, PATHS, REFUSE_PATH, RELEASE_PATH, ROLE_PASS_DONE_PATH, ROLE_PASS_IN_FLIGHT,
    ROLE_PASS_PATH, ROLE_PASS_UNCHANGED, TOKENS_REFRESH_PATH, WRITE_PERMIT_PATH,
};
use super::queue::{Queue, DEFAULT_REFRESH_SECS};
use super::role_pass::{BeginDecision, PassLedger, MAX_FIELD_LEN};
use super::roster::{Roster, RosterSource};
use super::table::{
    ClaimDecision, ExpiredAssignment, Held, Inputs, Mono, Policy, RefuseOutcome, RowState, Table,
};
use super::telemetry::{self, Call, Counters, HoldFacts};
use super::write_budget::{self, check_writer, Class, Decision, Pacing};
use super::write_gate::{Permit, WriteGate};
use super::write_hold;
use crate::step_role::StepRole;
use crate::telemetry::ops::MetricPoint;
use crate::tokens_pool::health::{CodexAccountHold, CodexQuotaRelease};

/// The span reason of a claim refused `held` by a no-progress hold
/// ([`super::table`], #12541). On the wire it is [`RefusalReason::Cooldown`]
/// (#12551), so a worker tells it from another host's live claim.
pub const NO_PROGRESS_REASON: &str = "no_progress_cooldown";

/// The span reason of a claim refused because its inputs equal those of the
/// last no-progress run of the same kind (#16722). On the wire it is
/// [`RefusalReason::Unchanged`].
pub const UNCHANGED_REASON: &str = "unchanged_inputs";

/// The span reason of a grant that deferred its lease comment (#17576): the
/// write gate stood, and the worker that asked to start the step without the
/// comment was granted anyway, spending nothing. On the wire it is
/// [`ClaimResponse::lease_deferred`](super::proto::ClaimResponse::lease_deferred).
pub const LEASE_DEFERRED_REASON: &str = "lease_deferred";

/// Wall-clock epoch seconds, the domain Codex hold deadlines (#15091) and
/// API-key observation deadlines (#16596) live in — the server's [`Clock`]
/// is uptime-based and cannot weigh them.
fn wall_epoch_now() -> u64 {
    #[cfg(test)]
    if let Some(pinned) = crate::api_keys_pool::bad_marks::test_clock::pinned() {
        return pinned;
    }
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

/// Wall-clock now, the burst calendar's domain (#17559). A test pins it
/// through the same per-thread clock as [`wall_epoch_now`].
fn wall_now() -> DateTime<Utc> {
    #[cfg(test)]
    if let Some(pinned) = crate::api_keys_pool::bad_marks::test_clock::pinned() {
        return DateTime::from_timestamp(i64::try_from(pinned).unwrap_or(i64::MAX), 0)
            .unwrap_or_default();
    }
    Utc::now()
}

/// Default TCP port of `loom-daemon fleet-dispatch serve`.
pub const DEFAULT_PORT: u16 = 7433;
/// Largest request body read.
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// Longest label digest a no-verdict pass may carry (#18047).
const MAX_LABELS_LEN: usize = 2048;
/// Largest request head read.
const MAX_HEAD_BYTES: usize = 16 * 1024;
/// How long a closing connection drains unread request bytes.
const LINGER: Duration = Duration::from_secs(1);

/// The listener's knobs.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Connections served at once; more are answered `503`.
    pub max_connections: usize,
    /// Time allowed to read the head, and again the body.
    pub read_timeout: Duration,
    /// How often rows are expired and counters flushed.
    pub sweep_interval: Duration,
    /// How often the roster is reloaded.
    pub roster_reload: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_connections: 256,
            read_timeout: Duration::from_secs(5),
            sweep_interval: Duration::from_secs(15),
            roster_reload: Duration::from_secs(300),
        }
    }
}

/// The server's monotonic clock.
pub trait Clock: Send + Sync + 'static {
    /// Now, since the clock's origin.
    fn now(&self) -> Mono;
}

/// [`Instant`]-backed: the origin is construction.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock(Instant);

impl SystemClock {
    /// A clock whose origin is now.
    #[must_use]
    pub fn start() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Mono {
        Mono(self.0.elapsed())
    }
}

/// One answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

/// The captain: identity, roster, table and counters.
pub struct Server<I: Identity> {
    identity: I,
    clock: Arc<dyn Clock>,
    epoch: String,
    roster: RwLock<Arc<Roster>>,
    table: Mutex<Table>,
    /// The fleet-wide issue-filing slot (#13918).
    filing: Mutex<FilingSlot>,
    /// The fleet-wide Champion and Guide passes (#18026).
    role_passes: Mutex<PassLedger>,
    /// The Judge passes that ended without a verdict (#18047), on disk.
    /// `None` on a server built without one, or whose file could not be read:
    /// its routes answer `503`, never an empty history.
    no_verdicts: Option<Mutex<no_verdict::Ledger>>,
    queue: Mutex<Queue>,
    counters: Mutex<Counters>,
    seq: AtomicU64,
    /// The captain's own token-pool dir, whose `.ranking` the heartbeat
    /// answer publishes as the fleet probe snapshot (#13942). `None` on a
    /// server built without one: the answer omits the field.
    token_probe: Option<PathBuf>,
    /// The last probe cycle already emitted as the captain-side per-account
    /// record (#13942): one record per distinct `.ranking` mtime, not one
    /// per heartbeat.
    last_probe_cycle: Mutex<Option<DateTime<Utc>>>,
    /// The captain's own workspace, whose `.loom/account-health.json` holds
    /// the Codex holds it learned locally (#15091); published alongside the
    /// fleet aggregate. `None` on a server built without one: the answer
    /// still republishes what workers report.
    codex_health: Option<PathBuf>,
    /// Live worker holds, including shorter plan deadlines observed after a
    /// longer one. A delayed release may supersede only the older observation.
    fleet_codex_holds: Mutex<Vec<CodexAccountHold>>,
    /// The fleet's plan-headroom observations as workers reported them
    /// (#16472): account name → the newest original observation time. Applied
    /// to the captain's own workspaces by maintenance, supersedes older plan holds in
    /// `fleet_codex_holds`, and republished on every answer until it ages out.
    fleet_codex_releases:
        Mutex<std::collections::BTreeMap<String, crate::tokens_pool::health::CodexQuotaRelease>>,
    /// Runs the captain's token-pool probe on demand (#13943, part 3 of
    /// #13893): one `tokens refresh --fleet` request probes now instead of
    /// at the next `tokenRankingRefresh` tick. `None` on a server built
    /// without one: the endpoint answers `503`.
    token_refresh:
        Option<Arc<dyn Fn() -> crate::token_ranking_refresh::RefreshOutcome + Send + Sync>>,
    /// The on-demand probe's coalescing slot (#13943).
    token_refresh_slot: tokio::sync::Mutex<TokenRefreshSlot>,
    /// The fleet's scoped API-key observations (#16596): what each roster
    /// host reported about a shared key, one record per scope, kept on the
    /// wall clock. Soft state like the rest: a restart starts it empty.
    key_marks: Mutex<Exchange>,
    /// Whether `(provider, account)` is registered in the captain's API-key
    /// pool (#16596). `None` on a server built without one: no account can
    /// be confirmed, so every key-mark report is refused (fail closed).
    account_registry: Option<AccountRegistry>,
    /// The captain's burst state for this fleet (#17558), read on each
    /// heartbeat, work request and claim: the running interval and the
    /// store's overlay, or `None` with none running. `None` on a server built
    /// without one: every answer omits the field, so a crew daemon keeps its
    /// baseline configuration.
    burst_source: Option<BurstSource>,
    /// The store's burst calendar, run on each sweep (#17559). `None` on a
    /// server built without one (every non-captain host): no scheduled burst
    /// is ever started from it.
    burst: Option<Arc<Scheduler>>,
    /// The one gate a content-creating permit passes (#17578): the fleet-wide
    /// hold on a content-creation block (#17575), then the writer identity's
    /// budget. Soft state like the rest.
    write_gate: Mutex<WriteGate>,
}

/// Reads the captain's burst state, now: the captain's ledger and the store's
/// cached definition behind one call.
type BurstSource = Arc<dyn Fn() -> Option<BurstState> + Send + Sync>;

/// Answers whether a pool account is registered, from names alone.
type AccountRegistry = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// What one on-demand probe left behind (#13943): why it failed (or did
/// not) and the probe instant the fleet now carries.
#[derive(Debug, Clone, PartialEq)]
struct TokenRefreshOutcome {
    error: Option<String>,
    probed_at: Option<DateTime<Utc>>,
}

/// The on-demand probe's coalescing state (#13943): a request that arrived
/// before the last probe completed joins that probe's answer instead of
/// starting a second one — the rate-limit the endpoint owes the pool, since
/// every concurrent operator is asking the same question.
#[derive(Default)]
struct TokenRefreshSlot {
    /// When the last on-demand probe completed, and what it answered.
    last: Option<(Mono, TokenRefreshOutcome)>,
}

impl<I: Identity> Server<I> {
    /// A server under `epoch` (a fresh one per process) with `roster`.
    /// Its grace window starts at the clock's `now`.
    pub fn new(
        identity: I,
        clock: Arc<dyn Clock>,
        roster: Roster,
        policy: Policy,
        epoch: String,
    ) -> Self {
        let table = Table::new(epoch.clone(), policy, clock.now(), roster.fleet_mode_hosts());
        let write_budget = roster.write_budget();
        Self {
            identity,
            clock,
            epoch,
            roster: RwLock::new(Arc::new(roster)),
            table: Mutex::new(table),
            filing: Mutex::new(FilingSlot::new()),
            role_passes: Mutex::new(PassLedger::new()),
            no_verdicts: None,
            queue: Mutex::new(Queue::new(Duration::from_secs(DEFAULT_REFRESH_SECS))),
            counters: Mutex::new(Counters::default()),
            seq: AtomicU64::new(0),
            token_probe: None,
            last_probe_cycle: Mutex::new(None),
            codex_health: None,
            fleet_codex_holds: Mutex::new(Vec::new()),
            fleet_codex_releases: Mutex::new(std::collections::BTreeMap::new()),
            token_refresh: None,
            token_refresh_slot: tokio::sync::Mutex::new(TokenRefreshSlot::default()),
            key_marks: Mutex::new(Exchange::new()),
            account_registry: None,
            burst: None,
            burst_source: None,
            write_gate: Mutex::new(WriteGate::new(write_hold::DEFAULT_HOLD, write_budget)),
        }
    }

    /// Publish the captain's burst state (#17558) on the heartbeat, the work
    /// request and the claim: `source` is asked on each, and what it returns
    /// rides the answer as [`proto::burst`](super::proto::HeartbeatResponse::burst).
    /// Read fresh, like [`Self::with_token_probe`]: a `burst on` or `off` on
    /// this host reaches every worker by its next answer.
    #[must_use]
    pub fn with_burst(mut self, source: Arc<dyn Fn() -> Option<BurstState> + Send + Sync>) -> Self {
        self.burst_source = Some(source);
        self
    }

    /// The burst state this answer carries.
    fn burst_state(&self) -> Option<BurstState> {
        self.burst_source.as_ref().and_then(|source| source())
    }

    /// Run the store's burst calendar from this captain (#17559): each
    /// maintenance sweep decides the occurrences that have fallen due.
    /// Nothing is scheduled without one.
    #[must_use]
    pub fn with_burst_scheduler(mut self, scheduler: Scheduler) -> Self {
        self.burst = Some(Arc::new(scheduler));
        self
    }

    /// Whether a burst scheduler is attached.
    #[must_use]
    pub fn has_burst_scheduler(&self) -> bool {
        self.burst.is_some()
    }

    /// One sweep of the burst calendar at `now`: a passed deadline is written
    /// down, and each due occurrence is decided once. Every record it
    /// appends is exported as a `loom.burst` span
    /// ([`crate::fleet_burst::telemetry::emit`]).
    pub fn schedule_bursts_at(&self, now: DateTime<Utc>) {
        let Some(scheduler) = &self.burst else {
            return;
        };
        crate::fleet_burst::telemetry::emit(&scheduler.tick(now));
    }

    /// Re-read the burst definition from the store. Blocking: the store reads
    /// the forge.
    pub fn reload_burst_definition(&self) {
        if let Some(scheduler) = &self.burst {
            scheduler.reload();
        }
    }

    /// Keep the Judge's no-verdict passes in `ledger` (#18047).
    #[must_use]
    pub fn with_no_verdicts(mut self, ledger: no_verdict::Ledger) -> Self {
        self.no_verdicts = Some(Mutex::new(ledger));
        self
    }

    /// The default length of the fleet-wide write hold (#17575,
    /// `fleet-dispatch serve --write-hold-secs`): how long every host's
    /// claim waits after a content-creation block whose refusal named no
    /// `Retry-After`. Clamped to [`write_hold::MAX_HOLD`].
    #[must_use]
    pub fn with_write_hold(mut self, default_hold: Duration) -> Self {
        self.write_gate
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_default_hold(default_hold);
        self
    }

    /// The content-creation budget's pacing (#17578, #17602): a rate of
    /// writes an hour the captain grants per writer identity, or off. Served
    /// from the roster's, which is the fleet store's
    /// `fleetDispatch.writeBudgetPerHour`; this is for a server built
    /// without one.
    #[must_use]
    pub fn with_write_budget(mut self, pacing: impl Into<Pacing>) -> Self {
        self.write_gate
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_pacing(self.clock.now(), pacing);
        self
    }

    /// Accept key-mark reports only for accounts registered in the API-key
    /// pool of `workspace` (#16596): an account is registered when its
    /// `<account>.env` file exists under the provider's directory in any pool
    /// root. Only file names are read, never credential values.
    #[must_use]
    pub fn with_api_key_pool(self, workspace: PathBuf) -> Self {
        self.with_account_registry(move |provider, account| {
            crate::api_keys_pool::paths::pool_roots(&workspace)
                .iter()
                .filter_map(|root| {
                    crate::api_keys_pool::paths::list_account_files(
                        &crate::api_keys_pool::paths::provider_dir(root, provider),
                    )
                    .ok()
                })
                .flatten()
                .any(|p| p.file_stem().and_then(|s| s.to_str()) == Some(account))
        })
    }

    /// Like [`Self::with_api_key_pool`], with the membership test supplied.
    #[must_use]
    pub fn with_account_registry(
        mut self,
        registry: impl Fn(&str, &str) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.account_registry = Some(Arc::new(registry));
        self
    }

    /// Publish the token-pool probe of the pool at `tokens_dir` on every
    /// heartbeat answer (#13942). Read fresh on each heartbeat: the file is
    /// tiny, the cadence is at most one answer per worker per
    /// [`super::worker::HEARTBEAT_GAP`], and a `tokens check --ranking` run
    /// landing mid-flight is picked up by the very next heartbeat.
    #[must_use]
    pub fn with_token_probe(mut self, tokens_dir: PathBuf) -> Self {
        self.token_probe = Some(tokens_dir);
        self
    }

    /// Publish the Codex holds of this host's registered workspaces (or of
    /// `workspace` when none is registered) alongside the fleet aggregate on every heartbeat answer (#15091): the captain is a
    /// host too, and holds its own ticks learn ride the same channel the
    /// workers' reports do. Read fresh on each heartbeat, like
    /// [`Self::with_token_probe`].
    #[must_use]
    pub fn with_codex_health(mut self, workspace: PathBuf) -> Self {
        self.codex_health = Some(workspace);
        self
    }

    /// Drop expired and superseded evidence, then add the worker's observations.
    /// An omitted hold stays live until its deadline or a measured release.
    fn ingest_codex_holds(
        holds: &mut Vec<CodexAccountHold>,
        reported: &[CodexAccountHold],
        releases: &[CodexQuotaRelease],
        now: u64,
    ) {
        holds.retain(|hold| {
            hold.cooldown_until > now && !releases.iter().any(|r| r.supersedes(hold))
        });
        for hold in reported
            .iter()
            .take(crate::tokens_pool::health::MAX_FLEET_HOLDS)
        {
            if !hold.is_carriable(now) || releases.iter().any(|r| r.supersedes(hold)) {
                continue;
            }
            hold.clone().merge_into(holds);
        }
    }

    /// Take a worker's reported plan-headroom observations into the fleet
    /// aggregate (#16472): the newest observation per account wins, aged-out
    /// entries are pruned, and the aggregate is bounded. Absence in a report clears nothing.
    fn ingest_codex_releases(&self, hb: &HeartbeatRequest, now: u64) {
        let Some(reported) = &hb.codex_releases else {
            return;
        };
        let mut known = self
            .fleet_codex_releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.retain(|_, release| release.can_order_holds(now));
        for release in reported
            .iter()
            .take(crate::tokens_pool::health::MAX_FLEET_HOLDS)
        {
            if !release.is_carriable(now) {
                continue;
            }
            let newer = known
                .get(&release.name)
                .is_none_or(|have| release.observed_at > have.observed_at);
            if !newer {
                continue;
            }
            if known.len() >= crate::tokens_pool::health::MAX_FLEET_HOLDS
                && !known.contains_key(&release.name)
            {
                continue;
            }
            known.insert(release.name.clone(), release.clone());
        }
    }

    /// Reconcile the captain's roots from maintenance, including after a
    /// failed write or a manual release that no peer has reported.
    fn reconcile_codex_releases(&self) {
        let Some(workspace) = &self.codex_health else {
            return;
        };
        let now = wall_epoch_now();
        let roots = crate::tokens_pool::health::codex_health_roots(workspace);
        let releases = self.known_codex_releases(&roots, now);
        if releases.is_empty() {
            return;
        }
        crate::tokens_pool::health::reconcile_codex_releases_across(
            &roots,
            &releases,
            crate::tokens_pool::health::FLEET_HOLD_PROVENANCE,
            now,
        );
    }

    /// Every plan-headroom observation the captain knows at `now`: its own
    /// workspaces' (a release from its session watch or a manual
    /// `accounts check --live --ranking`) merged with the fleet aggregate,
    /// newest per account, name-sorted (#16472).
    fn known_codex_releases(&self, roots: &[PathBuf], now: u64) -> Vec<CodexQuotaRelease> {
        let mut merged = std::collections::BTreeMap::new();
        for release in crate::tokens_pool::health::known_codex_releases_across(roots, now) {
            merged.insert(release.name.clone(), release);
        }
        let mut fleet = self
            .fleet_codex_releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        fleet.retain(|_, release| release.can_order_holds(now));
        for (name, release) in fleet.iter() {
            let next = match merged.remove(name) {
                Some(current) => current.relayed(release.clone()),
                None => release.clone(),
            };
            merged.insert(name.clone(), next);
        }
        merged.into_values().collect()
    }

    /// Apply a report and take its reply from the same ordered set of
    /// evidence. An overlapping heartbeat cannot merge a replay into a newer
    /// hold using a release snapshot taken before the newer hold arrived.
    fn codex_quota_snapshot(
        &self,
        hb: &HeartbeatRequest,
    ) -> (Option<Vec<CodexAccountHold>>, Option<Vec<CodexQuotaRelease>>) {
        let roots = self
            .codex_health
            .as_deref()
            .map(crate::tokens_pool::health::codex_health_roots)
            .unwrap_or_default();
        let now = wall_epoch_now();
        let (fleet, releases) = {
            let mut holds = self
                .fleet_codex_holds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.ingest_codex_releases(hb, now);
            let releases = self.known_codex_releases(&roots, now);
            Self::ingest_codex_holds(
                &mut holds,
                hb.codex_holds.as_deref().unwrap_or_default(),
                &releases,
                now,
            );
            (holds.clone(), releases)
        };
        let holds = crate::tokens_pool::health::reported_codex_holds(&roots, fleet, &releases, now);
        let releases: Vec<_> = releases
            .into_iter()
            .filter(|r| r.is_carriable(now))
            .take(crate::tokens_pool::health::MAX_FLEET_HOLDS)
            .collect();
        (holds, (!releases.is_empty()).then_some(releases))
    }

    /// Answer `POST /v1/tokens-refresh` by running `probe` on demand
    /// (#13943): an operator's `loom-daemon tokens refresh --fleet` probes
    /// the pool now instead of at the next refresh tick, and requests
    /// arriving while a probe runs coalesce into it. The probe is the same
    /// `tokens check --ranking` run the daemon's own
    /// `autonomous.tokenRankingRefresh` loop makes, writing the `.ranking`
    /// [`Self::with_token_probe`] publishes — a fleet-governed captain
    /// should wire the two from one workspace root.
    #[must_use]
    pub fn with_token_refresh(
        mut self,
        probe: Arc<dyn Fn() -> crate::token_ranking_refresh::RefreshOutcome + Send + Sync>,
    ) -> Self {
        self.token_refresh = Some(probe);
        self
    }

    /// The snapshot to publish, and the captain-side per-account record for
    /// a cycle this process has not yet emitted (#13942). Emits one point
    /// per account per distinct probe instant (the `.ranking` mtime), so
    /// SigNoz shows what the captain published each cycle without one point
    /// per heartbeat per worker.
    fn token_probe_snapshot(&self) -> Option<crate::tokens_pool::fleet_probe::TokenProbeSnapshot> {
        let dir = self.token_probe.as_ref()?;
        let snapshot = crate::tokens_pool::fleet_probe::snapshot_from_tokens_dir(dir)?;
        let mut last = self
            .last_probe_cycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *last != Some(snapshot.probed_at) {
            *last = Some(snapshot.probed_at);
            crate::observability::ops::emit_metrics(
                crate::tokens_pool::fleet_probe::published_cycle_points(&snapshot),
            );
        }
        Some(snapshot)
    }

    /// Set the full-refresh period (`fleetDispatch.queueRefreshSecs`).
    pub fn set_queue_refresh(&self, refresh: Duration) {
        self.queue().set_refresh(refresh);
    }

    /// Set whose issues the queue's classification trusts (#17660).
    pub fn set_queue_trust(&self, trust: crate::comment_trust::TrustPolicy) {
        self.queue().set_trust(trust);
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Feed the queue one worklist read. `changed` names the repos a change
    /// prompted a re-read of; `None` is the full refresh (a `304` then only
    /// advances the age). On a change-driven re-read, a repo the worklist lists
    /// but cannot vouch for keeps its entries, and one it omits leaves the
    /// queue; a full refresh drops any repo the worklist cannot vouch for.
    pub fn feed_queue(&self, tick: &TickWorklist, changed: Option<&BTreeSet<String>>) {
        let now = self.clock.now();
        let wall = chrono::Utc::now();
        let mut queue = self.queue();
        if tick.error_class().is_some() {
            return;
        }
        match changed {
            None if tick.outcome() == "not_modified" => queue.not_modified(now),
            None => {
                let snaps: Vec<_> = tick
                    .slugs()
                    .iter()
                    .filter_map(|s| tick.repo(s, wall).ok())
                    .collect();
                queue.refresh_all(now, snaps.iter().map(AsRef::as_ref));
            }
            Some(repos) => {
                let listed: BTreeSet<String> = tick.slugs().into_iter().collect();
                for repo in repos {
                    match tick.repo(repo, wall) {
                        Ok(snap) => queue.refresh_repos([snap.as_ref()]),
                        Err(_) if !listed.contains(repo) => queue.drop_repo(repo),
                        Err(_) => {}
                    }
                }
            }
        }
    }

    /// Whether the queue's full refresh is due.
    #[must_use]
    pub fn queue_refresh_due(&self) -> bool {
        self.queue().refresh_due(self.clock.now())
    }

    /// Entries the queue holds.
    #[must_use]
    pub fn queue_len(&self) -> usize {
        self.queue().len()
    }

    /// This process's epoch.
    #[must_use]
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Replace the roster (a reload), and apply the fleet store's
    /// content-creation budget pacing from now (#17578, #17602). The hold is
    /// not the pacing's and stands as it was.
    pub fn set_roster(&self, roster: Roster) {
        let expected = roster.fleet_mode_hosts();
        let (pacing, warning) =
            (roster.write_budget(), roster.write_budget_warning().map(str::to_string));
        self.write_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_pacing(self.clock.now(), pacing);
        if let Some(warning) = warning {
            log::warn!("fleet-dispatch: {warning}");
        }
        if let Ok(mut r) = self.roster.write() {
            *r = Arc::new(roster);
        }
        if let Ok(mut t) = self.table.lock() {
            t.set_expected(expected);
        }
    }

    fn roster(&self) -> Arc<Roster> {
        self.roster
            .read()
            .map_or_else(|p| Arc::clone(&p.into_inner()), |r| Arc::clone(&r))
    }

    /// Run `f` on the table, after expiring what is due (counted).
    fn with_table<T>(&self, f: impl FnOnce(&mut Table, Mono, &mut Counters) -> T) -> T {
        let now = self.clock.now();
        let mut table = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut counters = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = table.expire(now);
        counters.expired(expired);
        let out = f(&mut table, now, &mut counters);
        // After `f`: a claim inside it expires rows first, and they are
        // reported here too.
        let rows = table.take_expired();
        drop(counters);
        drop(table);
        for row in &rows {
            self.report_expired(row);
        }
        out
    }

    /// Emit the captain's span for an assignment that expired (#12875):
    /// `cause=lease_expired`, naming the host, repo, item, step and
    /// assignment id.
    fn report_expired(&self, row: &ExpiredAssignment) {
        log::info!(
            "fleet-dispatch: assignment {} ({} #{} {}) on {} expired",
            row.assignment_id,
            row.repo,
            row.item,
            row.step,
            row.host.as_deref().unwrap_or("-")
        );
        let call = Call {
            host: row.host.clone(),
            endpoint: telemetry::EXPIRE_ENDPOINT.to_string(),
            status: 0,
            result: telemetry::RESULT_EXPIRED,
            reason: Some(telemetry::CAUSE_LEASE_EXPIRED.to_string()),
            server_epoch: self.epoch.clone(),
            assignment_id: Some(row.assignment_id.clone()),
            item: Some((row.repo.clone(), row.item, row.step.clone())),
            merge_slot_holder: row.merge_slot_holder.clone().or_else(|| {
                (row.step == StepRole::ChampionMerge.as_str()).then(|| "none".to_string())
            }),
            ..Call::default()
        };
        telemetry::emit_call(&call, chrono::Utc::now(), self.next_seq());
        // #17575: a probe claim whose row expired answered like a release.
        let now = self.clock.now();
        let event = self
            .write_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .expired(now, row);
        if let Some(event) = event {
            self.report_write_hold(&event);
        }
    }

    /// The captain's span for one transition of the write hold (#17575):
    /// endpoint `write-hold`, the reason naming the transition, the host
    /// whose call made it, and how long the hold lasts or stood.
    fn report_write_hold(&self, event: &write_hold::Event) {
        if event.reason == write_hold::CAUSE {
            log::warn!(
                "fleet-dispatch: write hold armed by {}'s content-creation block; every claim \
                 waits {}s",
                event.host,
                event.retry_after_s.unwrap_or(0)
            );
        } else {
            log::info!(
                "fleet-dispatch: write hold {} ({}, {}ms)",
                event.reason,
                event.host,
                event.hold_ms
            );
        }
        let call = Call {
            host: Some(event.host.clone()),
            endpoint: telemetry::WRITE_HOLD_ENDPOINT.to_string(),
            status: 0,
            result: super::client::RESULT_OK,
            reason: Some(event.reason.to_string()),
            server_epoch: self.epoch.clone(),
            assignment_id: event.assignment_id.clone(),
            hold_ms: Some(event.hold_ms),
            retry_after_s: event.retry_after_s,
            ..Call::default()
        };
        telemetry::emit_call(&call, chrono::Utc::now(), self.next_seq());
    }

    /// Expire due rows, then flush the counters and the table's gauges
    /// (#12873) as metric points, both read under the one table lock.
    pub fn sweep(&self) {
        self.expire_filing();
        let points = self.sweep_points(Utc::now());
        if !points.is_empty() {
            crate::observability::ops::emit_metrics(points);
        }
    }

    /// [`Self::sweep`]'s points at wall-clock `wall_now`, after expiry.
    pub fn sweep_points(&self, wall_now: DateTime<Utc>) -> Vec<MetricPoint> {
        self.with_table(|table, now, counters| {
            let mut points = counters.take_points();
            let gauges = table.host_gauges(now, super::table::HEARTBEAT_FRESH);
            points.extend(super::telemetry::gauge_points(&gauges, wall_now));
            points
        })
    }

    /// Run `f` on the filing slot after expiring a hold that ran out (its
    /// span is emitted, #13918).
    fn with_filing<T>(&self, f: impl FnOnce(&mut FilingSlot, Mono) -> T) -> T {
        let now = self.clock.now();
        let (expired, out) = {
            let mut slot = self
                .filing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expired = slot.expire(now);
            let out = f(&mut slot, now);
            (expired, out)
        };
        if let Some(row) = &expired {
            self.report_filing_expired(row);
        }
        out
    }

    /// Expire the filing slot's hold if its TTL ran out (the sweep's pass).
    pub fn expire_filing(&self) {
        self.with_filing(|_, _| ());
    }

    /// The captain's span for a filing hold that was never unlocked: the host
    /// that lost it and how long it held it.
    fn report_filing_expired(&self, row: &ExpiredFiling) {
        log::warn!(
            "fleet-dispatch: filing lock held by {} ('{}') expired after {}s without an unlock",
            row.host,
            row.label,
            row.hold.as_secs()
        );
        let call = Call {
            host: Some(row.host.clone()),
            endpoint: telemetry::FILING_EXPIRE_ENDPOINT.to_string(),
            status: 0,
            result: telemetry::RESULT_EXPIRED,
            reason: Some(telemetry::CAUSE_LEASE_EXPIRED.to_string()),
            server_epoch: self.epoch.clone(),
            hold_ms: Some(u64::try_from(row.hold.as_millis()).unwrap_or(u64::MAX)),
            ..Call::default()
        };
        telemetry::emit_call(&call, chrono::Utc::now(), self.next_seq());
    }

    /// Resolve `peer` to its roster host id. `Err` is the reply to send.
    pub async fn identify(&self, peer: SocketAddr) -> Result<String, Reply> {
        match self.identity.whois(peer).await {
            Ok(node) => self
                .roster()
                .host_for(&node)
                .map(str::to_string)
                .ok_or_else(|| {
                    log::warn!(
                        "fleet-dispatch: refusing {peer}: tailnet node `{}` is not in the roster",
                        node.name
                    );
                    self.error(403, "caller is not a roster host")
                }),
            Err(IdentityError::NotAPeer) => {
                log::warn!("fleet-dispatch: refusing {peer}: not a tailnet peer");
                Err(self.error(403, "caller is not a tailnet peer"))
            }
            Err(e @ IdentityError::Unavailable(_)) => {
                log::warn!("fleet-dispatch: cannot identify {peer}: {e}");
                Err(self.error(503, "caller identity unavailable"))
            }
        }
    }

    /// Answer `host`'s already-identified request `body` on `path`.
    ///
    /// Every route but one: `/v1/tokens-refresh` waits out a captain-side
    /// probe run (#13943), so [`answer`] routes it to the async
    /// [`Self::tokens_refresh`] instead — a blocking probe must never sit
    /// on a runtime worker. This entry answers it `404` with a pointer
    /// there, so a caller that reaches it by mistake is told why.
    pub fn handle(&self, host: &str, path: &str, body: &[u8]) -> (Reply, Call) {
        let mut call = Call {
            host: Some(host.to_string()),
            endpoint: path.to_string(),
            server_epoch: self.epoch.clone(),
            result: "ok",
            ..Call::default()
        };
        let reply = match path {
            HEARTBEAT_PATH => self.heartbeat(host, body, &mut call),
            CLAIM_PATH => self.claim(host, body, &mut call),
            REFUSE_PATH => self.refuse(host, body, &mut call),
            RELEASE_PATH => self.release(host, body, &mut call),
            NEXT_PATH => self.next(host, body, &mut call),
            PARK_ENDED_PATH => self.park_ended(host, body, &mut call),
            FILING_LOCK_PATH => self.filing_lock(host, body, &mut call),
            FILING_UNLOCK_PATH => self.filing_unlock(host, body, &mut call),
            WRITE_PERMIT_PATH => self.write_permit(host, body, &mut call),
            TOKENS_REFRESH_PATH => Err(self
                .error(404, "the tokens-refresh route is served async (Server::tokens_refresh)")),
            KEY_MARKS_PATH => self.key_marks_report(host, body),
            KEY_MARKS_READ_PATH => self.key_marks_read(host, body),
            ROLE_PASS_PATH => self.role_pass(host, body, &mut call),
            ROLE_PASS_DONE_PATH => self.role_pass_done(host, body, &mut call),
            HELD_PATH => self.held(host, body, &mut call),
            NO_VERDICT_PATH => self.no_verdict(host, body, &mut call),
            NO_VERDICT_READ_PATH => self.no_verdict_read(host, body, &mut call),
            NO_VERDICT_CLEAR_PATH => self.no_verdict_clear(host, body, &mut call),
            _ => Err(self.error(404, "not found")),
        };
        let reply = reply.unwrap_or_else(|e| e);
        call.status = reply.status;
        if reply.status != 200 {
            call.result = "error";
        }
        (reply, call)
    }

    fn parse<T: DeserializeOwned + HostBody>(&self, host: &str, body: &[u8]) -> Result<T, Reply> {
        let parsed: T = serde_json::from_slice(body)
            .map_err(|e| self.error(400, &format!("malformed request body: {e}")))?;
        if parsed.host_id() != host {
            log::warn!(
                "fleet-dispatch: refusing a request from `{host}` that names host `{}`",
                parsed.host_id()
            );
            return Err(self.error(403, "host_id does not match the caller"));
        }
        Ok(parsed)
    }

    fn heartbeat(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let hb: HeartbeatRequest = self.parse(host, body)?;
        let grace = self.with_table(|t, now, _| t.heartbeat(now, host, &hb));
        let (codex_holds, codex_releases) = self.codex_quota_snapshot(&hb);
        call.reason = grace.then(|| "grace".to_string());
        Ok(self.ok(&HeartbeatResponse {
            server_epoch: self.epoch.clone(),
            grace,
            token_probe: self.token_probe_snapshot(),
            codex_holds,
            codex_releases,
            burst: self.burst_state(),
        }))
    }

    fn claim(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: ClaimRequest = self.parse(host, body)?;
        call.item = Some((req.repo.clone(), req.item, req.step.clone()));
        let inputs = Inputs::from_wire(req.kind.as_deref(), req.fingerprint.as_ref());
        // #17966: a version this build cannot order is no version at all.
        let version = req.daemon_version.as_deref().and_then(Version::parse);
        let mut hold_event = None;
        let mut lease_deferred = false;
        let mut hold_daemon_version = None;
        let decision = self.with_table(|t, now, counters| {
            // #17575: the fleet-wide write hold gates every claim before the
            // item's own policy, since a claim begins with the lease comment.
            // The host's own re-claim of its live grant renews it and passes.
            // It is assumed to write nothing; a host restarted mid-step would
            // write one fresh lease comment through (one writer, TTL-bounded).
            let renews_own = t.row(&req.repo, req.item).is_some_and(|row| {
                row.host.as_deref() == Some(host)
                    && matches!(row.state, RowState::Live | RowState::Granted)
                    && row.step == req.step
            });
            let mut gate = self
                .write_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // #17578: the lease comment's permit passes the one gate — the
            // hold, then the writer identity's budget — and is spent only
            // once the table grants the claim.
            let (permit, lapsed) = gate.permit(now, write_budget::DEFAULT_WRITER, Class::Verdict);
            hold_event = lapsed;
            // #17576: a step that starts without its lease comment (a merge,
            // a review or a fix) is granted through a closed gate when its
            // worker says it can: nothing is written before the step starts,
            // so nothing here waits for the gate, and no permit is spent.
            // The comment asks for its own on `/v1/write-permit`.
            let deferred = !renews_own
                && !matches!(permit, Permit::Open | Permit::Probe)
                && req.defer_lease == Some(true)
                && defers_lease(&req.step);
            lease_deferred = deferred;
            if !renews_own && !deferred {
                let refused = match permit {
                    Permit::Held { retry_after_s } => {
                        Some((RefusalReason::WriteHeld, retry_after_s))
                    }
                    Permit::Queued { retry_after_s } => {
                        Some((RefusalReason::WriteQueued, retry_after_s))
                    }
                    Permit::Open | Permit::Probe => None,
                };
                if let Some((reason, retry_after_s)) = refused {
                    counters.claim_refused(reason);
                    call.reason = Some(reason.as_str().to_string());
                    call.retry_after_s = Some(retry_after_s);
                    return ClaimDecision::Refused {
                        reason,
                        held_by: None,
                        holder_assignment_id: None,
                        retry_after_s,
                    };
                }
            }
            let (mut d, cooled) = t.claim_with_version(
                now,
                host,
                &req.repo,
                req.item,
                &req.step,
                inputs.as_ref(),
                version,
            );
            if let ClaimDecision::Refused { reason, .. } = &mut d {
                if let Some(hold) = cooled {
                    hold_daemon_version = hold.daemon_version;
                    let unchanged = *reason == RefusalReason::Unchanged;
                    if unchanged {
                        counters.claim_unchanged();
                    } else {
                        counters.claim_cooled();
                        *reason = RefusalReason::Cooldown;
                    }
                    let span_reason = if unchanged {
                        UNCHANGED_REASON
                    } else {
                        NO_PROGRESS_REASON
                    };
                    call.reason = Some(span_reason.to_string());
                    call.hold = Some(HoldFacts {
                        rung: hold.streak,
                        set_by_outcome: hold.set_by_outcome,
                        set_by_assignment_id: hold.set_by_assignment_id,
                        kind: hold.inputs.map(|i| i.kind),
                    });
                } else {
                    counters.claim_refused(*reason);
                }
            }
            if step_is_merge(&req.step) {
                call.merge_slot_holder = Some(slot_holder(t, &req.repo));
            }
            // A granted claim spends its lease comment's permit. The one the
            // gate offered as the probe, once granted: every other claim now
            // waits for its lease comment's answer. A deferred grant writes
            // no comment: it is never the probe and spends nothing.
            if !renews_own && !deferred {
                if let ClaimDecision::Granted { assignment_id, .. } = &d {
                    let spent = gate.take(now, write_budget::DEFAULT_WRITER, Class::Verdict);
                    debug_assert!(matches!(spent, Decision::Granted));
                    if permit == Permit::Probe {
                        hold_event = Some(gate.probe_started(now, host, assignment_id));
                    }
                }
            }
            if deferred && matches!(d, ClaimDecision::Granted { .. }) {
                call.reason = Some(LEASE_DEFERRED_REASON.to_string());
            }
            d
        });
        if let Some(event) = hold_event {
            self.report_write_hold(&event);
        }
        let burst = self.burst_state();
        let response = match decision {
            ClaimDecision::Granted {
                assignment_id,
                ttl_s,
                lineage,
                ..
            } => {
                call.result = "granted";
                call.assignment_id = Some(assignment_id.clone());
                if lease_deferred {
                    log::info!(
                        "fleet-dispatch: {step} claim of {repo} #{item} granted to {host} with \
                         its lease comment deferred (#17576)",
                        step = call.item.as_ref().map_or("-", |(_, _, s)| s.as_str()),
                        repo = call.item.as_ref().map_or("-", |(r, _, _)| r.as_str()),
                        item = call.item.as_ref().map_or(0, |(_, i, _)| *i),
                    );
                }
                ClaimResponse::granted(&self.epoch, assignment_id, ttl_s)
                    .with_lineage(lineage.as_ref())
                    .with_lease_deferred(lease_deferred)
                    .with_burst(burst)
            }
            ClaimDecision::Refused {
                reason,
                held_by,
                holder_assignment_id,
                retry_after_s,
            } => {
                call.result = "refused";
                call.held_by.clone_from(&held_by);
                call.holder_assignment_id = holder_assignment_id;
                call.retry_after_s = Some(retry_after_s);
                if call.reason.is_none() {
                    call.reason = Some(reason.as_str().to_string());
                }
                ClaimResponse::refused(&self.epoch, reason, held_by, retry_after_s)
                    .with_hold_kind(call.hold.as_ref().and_then(|hold| hold.kind.clone()))
                    .with_hold_daemon_version(hold_daemon_version)
                    .with_burst(burst)
            }
        };
        Ok(self.ok(&response))
    }

    /// Offer `host` up to `free_slots` items from the queue (#12817), granted
    /// as a claim would be, in rounds of at most one item per repo (design
    /// §7.4). An item that already has a row, a role outside the host's
    /// `roles_ok`, or a refused claim (hold, cooldown, merge serialisation)
    /// is skipped; the grace window answers empty. An empty list is an
    /// answer, never an error. The fleet-wide write hold (#17575) answers
    /// empty while it stands or a probe is in flight, and offers at most one
    /// item as the probe once its time passed. The content-creation budget
    /// (#17578) stops the offers once the writer identity has no permit
    /// free (`write_queued`, with the wait). While the gate stands, a worker
    /// that can start a step without its lease comment (#17576) is offered
    /// only the steps that can — a merge, a review or a fix — each with its
    /// comment deferred: no permit is spent, and nothing is written before
    /// the step starts.
    fn next(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: NextRequest = self.parse(host, body)?;
        let (mut by_repo, age) = {
            let queue = self.queue();
            let mut by_repo: Vec<std::collections::VecDeque<_>> = Vec::new();
            let mut repos: Vec<&str> = Vec::new();
            let now = self.clock.now();
            for entry in queue.entries().filter(|e| !queue.is_declined(now, host, e)) {
                match repos.iter().position(|r| *r == entry.repo) {
                    Some(i) => by_repo[i].push_back(entry.clone()),
                    None => {
                        repos.push(&entry.repo);
                        by_repo.push(std::iter::once(entry.clone()).collect());
                    }
                }
            }
            (by_repo, queue.age(self.clock.now()))
        };
        let slots = usize::try_from(req.free_slots).unwrap_or(usize::MAX);
        // #17966: an offer is granted as a claim would be, version included.
        let version = req.daemon_version.as_deref().and_then(Version::parse);
        let mut hold_event = None;
        let mut lease_deferred = false;
        let assignments = self.with_table(|t, now, counters| {
            let mut out: Vec<Assignment> = Vec::new();
            let mut gate = self
                .write_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // #17578: every offer begins with a lease comment, so each takes
            // a permit through the one gate; with none free, nothing more is
            // offered this call.
            let (permit, lapsed) = gate.permit(now, write_budget::DEFAULT_WRITER, Class::Verdict);
            hold_event = lapsed;
            let probe = permit == Permit::Probe;
            // #17576: the gate stands. A worker that can start a step without
            // its lease comment is offered only the steps that can, each
            // deferred: no permit is spent, and nothing is written before the
            // step starts. Any other worker is answered empty, as before.
            if let Permit::Held { retry_after_s } | Permit::Queued { retry_after_s } = permit {
                if req.defer_lease != Some(true) {
                    call.reason = Some(refusal_reason(permit).as_str().to_string());
                    call.retry_after_s = Some(retry_after_s);
                    return out;
                }
            }
            let deferred = !matches!(permit, Permit::Open | Permit::Probe);
            lease_deferred = deferred;
            let slots = if probe { slots.min(1) } else { slots };
            'rounds: while out.len() < slots {
                let mut progressed = false;
                for entries in &mut by_repo {
                    if out.len() >= slots {
                        break 'rounds;
                    }
                    while let Some(e) = entries.pop_front() {
                        let step = e.step.as_str();
                        let item = u64::from(e.item);
                        if !req.roles_ok.iter().any(|r| r == e.step.role_name())
                            || t.row(&e.repo, item).is_some()
                            || (deferred && !defers_lease(step))
                        {
                            continue;
                        }
                        // Before every grant, not once a round: the last
                        // permit pays for one row only. A deferred offer
                        // writes no comment and needs none.
                        if !deferred {
                            let permit = gate
                                .permit(now, write_budget::DEFAULT_WRITER, Class::Verdict)
                                .0;
                            match permit {
                                Permit::Open | Permit::Probe => {}
                                Permit::Held { retry_after_s }
                                | Permit::Queued { retry_after_s } => {
                                    call.reason = Some(refusal_reason(permit).as_str().to_string());
                                    call.retry_after_s = Some(retry_after_s);
                                    break 'rounds;
                                }
                            }
                        }
                        match t
                            .claim_with_version(now, host, &e.repo, item, step, None, version)
                            .0
                        {
                            ClaimDecision::Granted {
                                assignment_id,
                                ttl_s,
                                ..
                            } => {
                                if !deferred {
                                    let spent = gate.take(
                                        now,
                                        write_budget::DEFAULT_WRITER,
                                        Class::Verdict,
                                    );
                                    debug_assert!(matches!(spent, Decision::Granted));
                                }
                                out.push(Assignment {
                                    assignment_id,
                                    repo: e.repo.clone(),
                                    item,
                                    step: step.to_string(),
                                    ttl_s,
                                    lease_deferred: deferred,
                                });
                                progressed = true;
                                break;
                            }
                            ClaimDecision::Refused {
                                reason: RefusalReason::Grace,
                                ..
                            } => break 'rounds,
                            ClaimDecision::Refused { reason, .. } => counters.claim_refused(reason),
                        }
                    }
                }
                if !progressed {
                    break;
                }
            }
            if probe {
                if let Some(a) = out.first() {
                    hold_event = Some(gate.probe_started(now, host, &a.assignment_id));
                }
            }
            out
        });
        if let Some(event) = hold_event {
            self.report_write_hold(&event);
        }
        call.result = if assignments.is_empty() {
            "ok"
        } else {
            "granted"
        };
        if call.reason.is_none() {
            call.reason = match assignments.first() {
                Some(_) if lease_deferred => Some(LEASE_DEFERRED_REASON.to_string()),
                Some(_) => None,
                None => Some("empty".to_string()),
            };
        }
        Ok(self.ok(&NextResponse {
            server_epoch: self.epoch.clone(),
            queue_age_s: age.map(|a| a.as_secs()),
            assignments,
            burst: self.burst_state(),
        }))
    }

    /// `host`'s granted step refused (`reason` is its token). A
    /// `content_creation_blocked` refusal (#17575) also arms or re-arms the
    /// fleet-wide write hold, and is not a tombstone: the item did not fail,
    /// GitHub refused the write.
    fn refuse(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: RefuseRequest = self.parse(host, body)?;
        call.assignment_id = Some(req.assignment_id.clone());
        call.reason = Some(req.reason.clone());
        let blocked = req.reason == write_hold::CAUSE;
        let mut hold_event = None;
        let outcome = self.with_table(|t, now, counters| {
            if let Some(((repo, item), row)) = t.row_by_id(&req.assignment_id) {
                call.item = Some((repo.clone(), *item, row.step.clone()));
            }
            counters.refused(&req.reason);
            let outcome = t.refuse_for_relaunch(
                now,
                host,
                &req.assignment_id,
                &req.reason,
                req.relaunch_in_s,
            );
            if outcome == (RefuseOutcome::Held { granted: true }) {
                counters.claim_lost_after_grant += 1;
            }
            // #17575: a content-creation block arms or re-arms the fleet-wide
            // hold whatever the row says; a probe refused for any other
            // reason still proves its write landed.
            hold_event = self
                .write_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .refused(now, host, &req.assignment_id, blocked, req.retry_after_s);
            outcome
        });
        if let Some(event) = hold_event {
            self.report_write_hold(&event);
        }
        if matches!(outcome, RefuseOutcome::Dropped | RefuseOutcome::Held { .. })
            && req.reason != crate::session_exec::refusal::SEAT_BUSY_REASON
            && !blocked
        {
            if let Some((repo, item, _)) = &call.item {
                // An accepted owner's definitive refusal suppresses the candidate
                // until its next forge revision (§10.3). A busy local seat
                // only gives back the assignment so another worker may try.
                if let Ok(item) = u32::try_from(*item) {
                    let now = self.clock.now();
                    let mut queue = self.queue();
                    let placement = super::queue::PLACEMENT_REFUSALS.contains(&req.reason.as_str());
                    if !(placement && queue.decline(now, host, repo, item)) {
                        queue.tombstone(repo, item);
                    }
                }
            }
        }
        Ok(self.ok(&AckResponse {
            server_epoch: self.epoch.clone(),
            known: outcome != RefuseOutcome::Unknown,
            park: false,
        }))
    }

    /// `host` asks for the fleet-wide issue-filing slot (#13918). A refusal
    /// is an answer, not an error. Not gated on the start-up grace window: the
    /// slot is soft state, so a restarted captain simply grants it again to a
    /// holder's refresh rather than wedge filing for the grace period.
    fn filing_lock(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: FilingLockRequest = self.parse(host, body)?;
        check_holder(&req.holder).map_err(|m| self.error(400, m))?;
        let label: String = req.label.chars().take(64).collect();
        let decision = self.with_filing(|slot, now| slot.lock(now, host, &req.holder, &label));
        let response = match decision {
            LockDecision::Granted { ttl_s, refreshed } => {
                call.result = "granted";
                call.reason = Some(if refreshed { "refreshed" } else { "granted" }.to_string());
                log::info!(
                    "fleet-dispatch: filing lock to {host} ('{label}', refreshed={refreshed})"
                );
                FilingLockResponse {
                    server_epoch: self.epoch.clone(),
                    granted: true,
                    ttl_s: Some(ttl_s),
                    held_by: None,
                    retry_after_s: None,
                }
            }
            LockDecision::Held {
                held_by,
                retry_after_s,
            } => {
                call.result = "refused";
                call.reason = Some("held".to_string());
                call.held_by = Some(held_by.clone());
                call.retry_after_s = Some(retry_after_s);
                FilingLockResponse {
                    server_epoch: self.epoch.clone(),
                    granted: false,
                    ttl_s: None,
                    held_by: Some(held_by),
                    retry_after_s: Some(retry_after_s),
                }
            }
        };
        Ok(self.ok(&response))
    }

    /// `host` releases the filing slot it holds (#13918); a no-op unless the
    /// host and `holder` are the grant's.
    fn filing_unlock(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: FilingUnlockRequest = self.parse(host, body)?;
        check_holder(&req.holder).map_err(|m| self.error(400, m))?;
        let outcome = self.with_filing(|slot, now| slot.unlock(now, host, &req.holder));
        let known = match outcome {
            UnlockOutcome::Released { hold } => {
                call.reason = Some("released".to_string());
                call.hold_ms = Some(u64::try_from(hold.as_millis()).unwrap_or(u64::MAX));
                true
            }
            UnlockOutcome::NotHolder => {
                call.reason = Some("not_holder".to_string());
                false
            }
            UnlockOutcome::Empty => {
                call.reason = Some("empty".to_string());
                false
            }
        };
        Ok(self.ok(&AckResponse {
            server_epoch: self.epoch.clone(),
            known,
            park: false,
        }))
    }

    /// `host` asks to make a role's pass of a queue (#18026). Soft state
    /// like the filing slot, so not gated on the grace window.
    fn role_pass(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: RolePassRequest = self.parse(host, body)?;
        check_pass_fields(&[&req.repo, &req.role, &req.fingerprint])
            .map_err(|m| self.error(400, m))?;
        let decision = self.role_passes().begin(
            self.clock.now(),
            host,
            &req.repo,
            &req.role,
            &req.fingerprint,
        );
        let (reason, held_by, retry_after_s) = match decision {
            BeginDecision::Run => (None, None, None),
            BeginDecision::Unchanged {
                passed_by,
                retry_after_s,
            } => (Some(ROLE_PASS_UNCHANGED), Some(passed_by), Some(retry_after_s)),
            BeginDecision::InFlight {
                held_by,
                retry_after_s,
            } => (Some(ROLE_PASS_IN_FLIGHT), Some(held_by), Some(retry_after_s)),
        };
        call.result = if reason.is_some() {
            "refused"
        } else {
            "granted"
        };
        call.reason = reason.map(str::to_string);
        call.held_by.clone_from(&held_by);
        call.retry_after_s = retry_after_s;
        Ok(self.ok(&RolePassResponse {
            server_epoch: self.epoch.clone(),
            granted: reason.is_none(),
            reason: reason.map(str::to_string),
            held_by,
            retry_after_s,
        }))
    }

    /// `host`'s granted pass ended (#18026).
    fn role_pass_done(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: RolePassDoneRequest = self.parse(host, body)?;
        check_pass_fields(&[&req.repo, &req.role, &req.fingerprint])
            .map_err(|m| self.error(400, m))?;
        let known = self.role_passes().end(
            self.clock.now(),
            host,
            &req.repo,
            &req.role,
            &req.fingerprint,
            req.ok,
        );
        call.reason = Some(if req.ok { "passed" } else { "failed" }.to_string());
        Ok(self.ok(&AckResponse {
            server_epoch: self.epoch.clone(),
            known,
            park: false,
        }))
    }

    fn role_passes(&self) -> std::sync::MutexGuard<'_, PassLedger> {
        self.role_passes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A worker's park of an item ended, or it made none (#13919): forget the
    /// item's fast-fail streak and park order. An operator's clear also lifts
    /// the item's no-progress hold; a TTL expiry does not (#14047).
    fn park_ended(&self, host: &str, body: &[u8], _call: &mut Call) -> Result<Reply, Reply> {
        let req: ParkEndedRequest = self.parse(host, body)?;
        let known = self.with_table(|t, _, _| t.end_fast_fail_park(&req.repo, req.item, req.cause));
        Ok(self.ok(&AckResponse {
            server_epoch: self.epoch.clone(),
            known,
            park: false,
        }))
    }

    /// `POST /v1/key-marks` (#16596): `host` reports what it saw of pooled
    /// API keys. The exchange is applied before this returns, so the answer
    /// is written only once another host's read can see what it accepted. A
    /// malformed report is refused whole (`400`) and changes nothing, and the
    /// reporter is the verified caller, whatever the body says. Soft state
    /// like the filing slot, so not gated on the grace window.
    fn key_marks_report(&self, host: &str, body: &[u8]) -> Result<Reply, Reply> {
        let req: KeyMarksRequest = self.parse(host, body)?;
        let outcome = {
            let mut exchange = self
                .key_marks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let registry = self.account_registry.as_ref();
            exchange
                .report(host, &req.observations, wall_epoch_now(), &|provider, account| {
                    registry.is_some_and(|known| known(provider, account))
                })
                .map_err(|rejection| self.error(400, &rejection.message()))?
        };
        if outcome.accepted > 0 {
            log::info!(
                "fleet-dispatch: {host} reported {} API-key observation(s), {} discarded",
                outcome.accepted,
                outcome.discarded
            );
        }
        let (accepted, discarded) = outcome.counts();
        Ok(self.ok(&KeyMarksResponse {
            server_epoch: self.epoch.clone(),
            accepted,
            discarded,
        }))
    }

    /// `POST /v1/key-marks-read` (#16596): every live observation, on
    /// demand, for a host about to choose a key.
    fn key_marks_read(&self, host: &str, body: &[u8]) -> Result<Reply, Reply> {
        let _req: KeyMarksReadRequest = self.parse(host, body)?;
        let observations = {
            let mut exchange = self
                .key_marks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            exchange.snapshot(wall_epoch_now())
        };
        Ok(self.ok(&KeyMarksReadResponse {
            server_epoch: self.epoch.clone(),
            observations,
        }))
    }

    /// `POST /v1/held` (#18047): a reader asks who the captain's record
    /// holds for `(repo, item)`. A read: nothing is granted, renewed or
    /// ended, and it is not gated on the start-up grace window — a reader
    /// must get an answer, and the answer's `grace` says the table may
    /// still be rebuilding, so a `held` of `false` may only mean "not heard
    /// yet". The first reader of the assignment table in place of a lease
    /// comment, in the order the operator set for #18047.
    fn held(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: HeldRequest = self.parse(host, body)?;
        if req.repo.trim().is_empty() || req.repo.len() > MAX_FIELD_LEN {
            return Err(self.error(400, "repo must name one repository"));
        }
        let Held { row, grace } = self.with_table(|t, now, _| t.held(now, &req.repo, req.item));
        call.reason = Some(if row.is_some() { "held" } else { "free" }.to_string());
        let answer = match row {
            Some(row) => {
                call.item = Some((req.repo.clone(), req.item, row.step.clone()));
                call.held_by.clone_from(&row.host);
                HeldResponse {
                    server_epoch: self.epoch.clone(),
                    held: true,
                    host: row.host.clone(),
                    step: Some(row.step.clone()),
                    assignment_id: Some(row.assignment_id.clone()),
                    state: Some(match row.state {
                        RowState::Granted => HeldState::Granted,
                        RowState::Live => HeldState::Live,
                        RowState::Held => HeldState::Held,
                        RowState::Relaunch { .. } => HeldState::Relaunch,
                    }),
                    grace,
                }
            }
            None => HeldResponse::free(self.epoch.clone(), grace),
        };
        Ok(self.ok(&answer))
    }

    /// The no-verdict ledger, for a call about PR `item` of `repo` at `head`.
    fn no_verdicts(
        &self,
        call: &mut Call,
        (repo, item, head): (&str, u64, &str),
    ) -> Result<std::sync::MutexGuard<'_, no_verdict::Ledger>, Reply> {
        if repo.trim().is_empty() || repo.len() > MAX_FIELD_LEN {
            return Err(self.error(400, "repo must name one repository"));
        }
        if head.is_empty() || head.len() > 64 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.error(400, "head must be a commit id"));
        }
        call.item = Some((repo.to_string(), item, StepRole::Judge.as_str().to_string()));
        let ledger = self
            .no_verdicts
            .as_ref()
            .ok_or_else(|| self.error(503, "this captain keeps no no-verdict ledger"))?;
        Ok(ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// The reply for a ledger write that did not reach the disk.
    fn ledger_error(&self, e: &std::io::Error) -> Reply {
        log::warn!("fleet-dispatch: the no-verdict ledger could not be written: {e}");
        self.error(503, "the no-verdict ledger could not be written")
    }

    /// `POST /v1/no-verdict` (#18047): a Judge pass ended without a verdict.
    /// Answered once the pass is on disk. Like the two routes below it is not
    /// gated on the grace window: the ledger outlives the process.
    fn no_verdict(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: NoVerdictRequest = self.parse(host, body)?;
        check_pass_fields(&[&req.lease_host, &req.sweep])
            .map_err(|_| self.error(400, "lease_host and sweep must be 1 to 200 bytes"))?;
        if req.labels.len() > MAX_LABELS_LEN {
            return Err(self.error(400, "labels is too long"));
        }
        let pass = NoVerdictPass {
            head: req.head.to_ascii_lowercase(),
            labels: req.labels,
            lease_host: req.lease_host,
            sweep: req.sweep,
            lease: req.lease,
            at: wall_now(),
        };
        let new = self
            .no_verdicts(call, (&req.repo, req.item, &req.head))?
            .record(&req.repo, req.item, pass)
            .map_err(|e| self.ledger_error(&e))?;
        call.reason = Some(if new { "recorded" } else { "known" }.to_string());
        Ok(self.ok(&AckResponse {
            server_epoch: self.epoch.clone(),
            known: !new,
            park: false,
        }))
    }

    /// `POST /v1/no-verdict-read` (#18047): a PR's passes at one head.
    fn no_verdict_read(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: NoVerdictReadRequest = self.parse(host, body)?;
        let passes = self
            .no_verdicts(call, (&req.repo, req.item, &req.head))?
            .at_head(&req.repo, req.item, &req.head);
        Ok(self.ok(&NoVerdictReadResponse {
            server_epoch: self.epoch.clone(),
            passes,
        }))
    }

    /// `POST /v1/no-verdict-clear` (#18047): the operator's `backstop-clear`.
    fn no_verdict_clear(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: NoVerdictClearRequest = self.parse(host, body)?;
        let cleared = self
            .no_verdicts(call, (&req.repo, req.item, &req.head))?
            .clear(&req.repo, req.item, &req.head, wall_now())
            .map_err(|e| self.ledger_error(&e))?;
        Ok(self.ok(&NoVerdictClearResponse {
            server_epoch: self.epoch.clone(),
            cleared: cleared as u64,
        }))
    }

    /// `POST /v1/write-permit` (#17578): a content-creating write that stays
    /// direct asks for its permit, through the one gate a claim's lease
    /// comment passes — the hold, then the writer identity's budget. A
    /// refusal is an answer, not an error. Not gated on the start-up grace
    /// window: the gate is soft state, like the filing slot. Every grant
    /// carries a `permit_id` the caller answers through `/v1/refuse` when
    /// GitHub blocked its write, or `/v1/release` when it landed.
    fn write_permit(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: WritePermitRequest = self.parse(host, body)?;
        check_writer(&req.writer).map_err(|m| self.error(400, m))?;
        let now = self.clock.now();
        let mut counters = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (response, event) = {
            let mut gate = self
                .write_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let writer = write_budget::canonical_writer(&req.writer);
            let (permit, lapsed) = gate.permit(now, writer, req.class);
            let mut probe = None;
            let response = match permit {
                Permit::Open | Permit::Probe => {
                    // Every grant is named, so a block on any write can be
                    // reported (`/v1/refuse`) and arm the hold.
                    let permit_id = new_permit_id();
                    let spent = gate.take(now, writer, req.class);
                    debug_assert!(matches!(spent, Decision::Granted));
                    call.assignment_id = Some(permit_id.clone());
                    if permit == Permit::Probe {
                        probe = Some(gate.probe_started(now, host, &permit_id));
                    }
                    log::debug!(
                        "fleet-dispatch: write permit to {host} ({} as {}, {})",
                        req.class.as_str(),
                        req.writer,
                        gate.level(now, writer)
                            .map_or_else(|| "unpaced".to_string(), |left| format!("{left} left"))
                    );
                    call.result = "granted";
                    call.reason = Some(req.class.as_str().to_string());
                    WritePermitResponse {
                        server_epoch: self.epoch.clone(),
                        granted: true,
                        reason: None,
                        retry_after_s: None,
                        permit_id: Some(permit_id),
                    }
                }
                Permit::Held { retry_after_s } | Permit::Queued { retry_after_s } => {
                    let reason = refusal_reason(permit);
                    counters.permit_refused(reason);
                    call.result = "refused";
                    call.reason = Some(reason.as_str().to_string());
                    call.retry_after_s = Some(retry_after_s);
                    log::info!(
                        "fleet-dispatch: write permit to {host} refused {} (retry in {retry_after_s}s)",
                        reason.as_str()
                    );
                    WritePermitResponse {
                        server_epoch: self.epoch.clone(),
                        granted: false,
                        reason: Some(reason),
                        retry_after_s: Some(retry_after_s),
                        permit_id: None,
                    }
                }
            };
            (response, probe.or(lapsed))
        };
        drop(counters);
        if let Some(event) = event {
            self.report_write_hold(&event);
        }
        Ok(self.ok(&response))
    }

    fn release(&self, host: &str, body: &[u8], call: &mut Call) -> Result<Reply, Reply> {
        let req: ReleaseRequest = self.parse(host, body)?;
        call.assignment_id = Some(req.assignment_id.clone());
        call.reason = Some(req.outcome.clone());
        let mut hold_event = None;
        let released = self.with_table(|t, now, _| {
            if let Some(((repo, item), row)) = t.row_by_id(&req.assignment_id) {
                call.item = Some((repo.clone(), *item, row.step.clone()));
            }
            let inputs = Inputs::from_wire(req.kind.as_deref(), req.fingerprint.as_ref());
            let released = t.release_for_relaunch(
                now,
                host,
                &req.assignment_id,
                &req.outcome,
                inputs,
                req.relaunch_in_s,
                req.gate.as_deref(),
                req.daemon_version.as_deref().and_then(Version::parse),
            );
            if let Some((repo, _, step)) = &call.item {
                if step_is_merge(step) {
                    call.merge_slot_holder = Some(slot_holder(t, repo));
                }
            }
            // #17575: the probe's step ran, so its lease comment landed.
            hold_event = self
                .write_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .released(now, host, &req.assignment_id);
            released
        });
        if let Some(event) = hold_event {
            self.report_write_hold(&event);
        }
        Ok(self.ok(&AckResponse {
            server_epoch: self.epoch.clone(),
            known: released.known,
            park: released.park,
        }))
    }

    /// `POST /v1/tokens-refresh` (#13943, part 3 of #13893): run the
    /// captain's token-pool probe now — or join the one already running —
    /// and answer with the probe instant the fleet's snapshots now carry.
    ///
    /// Async where every other route is sync: the answer honestly waits out
    /// the probe (bounded by the runner's own timeout) on the blocking
    /// pool, so a caller's exit 0 means the probe has landed in `.ranking`
    /// and the next heartbeat publishes it. Not gated on the start-up grace
    /// window, like the filing lock: a probe is not soft dispatch state a
    /// restarted captain lost, and it touches no table rows.
    pub async fn tokens_refresh(&self, host: &str, body: &[u8]) -> (Reply, Call) {
        let mut call = Call {
            host: Some(host.to_string()),
            endpoint: TOKENS_REFRESH_PATH.to_string(),
            server_epoch: self.epoch.clone(),
            result: "ok",
            ..Call::default()
        };
        let reply = match self.tokens_refresh_answer(host, body, &mut call).await {
            Ok(reply) => reply,
            Err(reply) => reply,
        };
        call.status = reply.status;
        if reply.status != 200 {
            call.result = "error";
        }
        (reply, call)
    }

    async fn tokens_refresh_answer(
        &self,
        host: &str,
        body: &[u8],
        call: &mut Call,
    ) -> Result<Reply, Reply> {
        let _req: TokensRefreshRequest = self.parse(host, body)?;
        let arrived = self.clock.now();
        let mut slot = self.token_refresh_slot.lock().await;
        // Coalescing (#13943): a probe that completed after this request
        // arrived IS this request's probe — the running one already wrote
        // the `.ranking` the fleet will carry, so a second run would spend
        // probe quota to learn the same thing.
        if let Some((done_at, outcome)) = &slot.last {
            if *done_at > arrived {
                call.reason = Some("coalesced".to_string());
                if outcome.error.is_some() {
                    call.result = "error";
                }
                log::info!(
                    "fleet-dispatch: tokens refresh for {host} coalesced into the running probe"
                );
                return Ok(self.refresh_reply(outcome.clone(), true));
            }
        }
        let Some(probe) = self.token_refresh.clone() else {
            return Err(self.error(503, "this captain runs no token probe (built without a pool)"));
        };
        let outcome = match tokio::task::spawn_blocking(move || probe()).await {
            Ok(crate::token_ranking_refresh::RefreshOutcome::Success) => {
                call.reason = Some("probed".to_string());
                TokenRefreshOutcome {
                    error: None,
                    // The publish-side read of the `.ranking` the probe just
                    // wrote: the same snapshot the next heartbeat carries,
                    // cycle record and all (`token_probe_snapshot`).
                    probed_at: self.token_probe_snapshot().map(|s| s.probed_at),
                }
            }
            Ok(crate::token_ranking_refresh::RefreshOutcome::Failure(reason)) => {
                call.result = "error";
                call.reason = Some("probe_failed".to_string());
                log::warn!("fleet-dispatch: tokens refresh for {host}: the probe failed: {reason}");
                TokenRefreshOutcome {
                    error: Some(reason),
                    probed_at: None,
                }
            }
            Err(e) => {
                return Err(self.error(500, &format!("the token probe task failed: {e}")));
            }
        };
        let reply = self.refresh_reply(outcome.clone(), false);
        slot.last = Some((self.clock.now(), outcome));
        log::info!("fleet-dispatch: tokens refresh for {host} ran the captain's probe");
        Ok(reply)
    }

    /// The refresh route's answer body.
    fn refresh_reply(&self, outcome: TokenRefreshOutcome, coalesced: bool) -> Reply {
        self.ok(&TokensRefreshResponse {
            server_epoch: self.epoch.clone(),
            probed_at: outcome.probed_at,
            coalesced,
            error: outcome.error,
        })
    }

    fn ok<T: serde::Serialize>(&self, body: &T) -> Reply {
        match serde_json::to_string(body) {
            Ok(body) => Reply { status: 200, body },
            Err(e) => self.error(500, &format!("encoding the response failed: {e}")),
        }
    }

    /// An error reply carrying `server_epoch`.
    #[must_use]
    pub fn error(&self, status: u16, message: &str) -> Reply {
        let body = serde_json::to_string(&ErrorResponse {
            server_epoch: self.epoch.clone(),
            error: message.to_string(),
        })
        .unwrap_or_else(|_| format!(r#"{{"server_epoch":"{}","error":"error"}}"#, self.epoch));
        Reply { status, body }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }
}

/// Why the gate refused a permit: the hold stands, or the budget is out.
fn refusal_reason(permit: Permit) -> RefusalReason {
    match permit {
        Permit::Held { .. } => RefusalReason::WriteHeld,
        Permit::Queued { .. } | Permit::Open | Permit::Probe => RefusalReason::WriteQueued,
    }
}

/// A probe permit's id, which its caller answers `/v1/release` and
/// `/v1/refuse` with in place of an assignment id.
fn new_permit_id() -> String {
    format!("write-{}", uuid::Uuid::new_v4().simple())
}

/// A role pass's `repo`, `role` and `fingerprint`: non-empty and bounded.
fn check_pass_fields(fields: &[&str]) -> Result<(), &'static str> {
    if fields
        .iter()
        .any(|f| f.is_empty() || f.len() > MAX_FIELD_LEN)
    {
        return Err("repo, role and fingerprint must be 1 to 200 bytes");
    }
    Ok(())
}

/// A filing `holder` id: non-empty and bounded.
fn check_holder(holder: &str) -> Result<(), &'static str> {
    if holder.is_empty() || holder.len() > MAX_HOLDER_LEN {
        return Err("holder must be 1 to 128 bytes");
    }
    Ok(())
}

fn step_is_merge(step: &str) -> bool {
    step == StepRole::ChampionMerge.as_str()
}

/// The `merge_slot_holder` span value: the repo's `champion_merge` holder,
/// or `none` (#13009).
fn slot_holder(t: &Table, repo: &str) -> String {
    t.merge_holder(repo).unwrap_or("none").to_string()
}

/// A request body that names its host.
trait HostBody {
    fn host_id(&self) -> &str;
}

macro_rules! host_body {
    ($($t:ty),*) => {$(
        impl HostBody for $t {
            fn host_id(&self) -> &str {
                &self.host_id
            }
        }
    )*};
}
host_body!(
    HeartbeatRequest,
    ClaimRequest,
    RefuseRequest,
    ReleaseRequest,
    NextRequest,
    ParkEndedRequest,
    FilingLockRequest,
    FilingUnlockRequest,
    TokensRefreshRequest,
    KeyMarksRequest,
    KeyMarksReadRequest,
    WritePermitRequest,
    RolePassRequest,
    RolePassDoneRequest,
    HeldRequest,
    NoVerdictRequest,
    NoVerdictReadRequest,
    NoVerdictClearRequest
);

/// A parsed request head.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Head {
    method: String,
    path: String,
    content_length: Option<usize>,
}

/// Read the request line and headers, bounded by [`MAX_HEAD_BYTES`].
async fn read_head<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Result<Head, String> {
    let mut total = 0usize;
    let mut request_line: Option<String> = None;
    let mut content_length = None;
    loop {
        let mut line = String::new();
        let n = (&mut *reader)
            .take((MAX_HEAD_BYTES - total + 1) as u64)
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed inside the request head".into());
        }
        total += n;
        if total > MAX_HEAD_BYTES {
            return Err("request head too large".into());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if request_line.is_none() {
            request_line = Some(trimmed.to_string());
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .map_err(|_| "bad Content-Length".to_string())?,
                );
            } else if name.trim().eq_ignore_ascii_case("transfer-encoding") {
                return Err("Transfer-Encoding is not supported".into());
            }
        }
    }
    let line = request_line.unwrap_or_default();
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err("malformed request line".into());
    };
    if !version.starts_with("HTTP/1.") {
        return Err("unsupported HTTP version".into());
    }
    Ok(Head {
        method: method.to_string(),
        path: target.split('?').next().unwrap_or(target).to_string(),
        content_length,
    })
}

async fn write_reply(stream: &mut TcpStream, reply: &Reply) -> std::io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

/// Serve one connection from `peer`.
async fn serve_connection<I: Identity>(
    mut stream: TcpStream,
    peer: SocketAddr,
    server: Arc<Server<I>>,
    opts: Options,
) {
    let started_at = chrono::Utc::now();
    let clock = Instant::now();
    let (reply, mut call) = answer(&mut stream, peer, &server, opts).await;
    call.latency_ms = u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Err(e) = write_reply(&mut stream, &reply).await {
        log::debug!("fleet-dispatch: writing to {peer} failed: {e}");
    }
    telemetry::emit_call(&call, started_at, server.next_seq());
    linger_close(stream).await;
}

/// Close after a reply that may have left request bytes unread (a refusal
/// sent before the body was read): half-close, then discard what the client
/// still sends, briefly and boundedly. Closing a socket with unread input
/// resets it, and a reset can destroy the reply before the client reads it.
async fn linger_close(mut stream: TcpStream) {
    if stream.shutdown().await.is_err() {
        return;
    }
    let drain = async {
        let mut sink = [0u8; 4096];
        let mut left = MAX_BODY_BYTES + MAX_HEAD_BYTES;
        while left > 0 {
            match stream.read(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    };
    let _ = tokio::time::timeout(LINGER, drain).await;
}

type Answered = (Reply, Call);

async fn answer<I: Identity>(
    stream: &mut TcpStream,
    peer: SocketAddr,
    server: &Server<I>,
    opts: Options,
) -> Answered {
    let mut call = Call {
        endpoint: "other".into(),
        server_epoch: server.epoch().to_string(),
        result: "error",
        ..Call::default()
    };
    let fail = |reply: Reply, mut call: Call, why: &str| {
        call.status = reply.status;
        call.reason = Some(why.to_string());
        (reply, call)
    };
    let host = match server.identify(peer).await {
        Ok(h) => h,
        Err(reply) => {
            let why = if reply.status == 403 {
                "forbidden"
            } else {
                "identity_unavailable"
            };
            return fail(reply, call, why);
        }
    };
    call.host = Some(host.clone());
    let mut reader = BufReader::new(stream);
    let head = match tokio::time::timeout(opts.read_timeout, read_head(&mut reader)).await {
        Ok(Ok(head)) => head,
        Ok(Err(e)) => return fail(server.error(400, &e), call, "malformed"),
        Err(_) => return fail(server.error(408, "request head timed out"), call, "timeout"),
    };
    if PATHS.contains(&head.path.as_str()) {
        call.endpoint.clone_from(&head.path);
    } else {
        return fail(server.error(404, "not found"), call, "not_found");
    }
    if head.method != "POST" {
        return fail(server.error(405, "only POST is supported"), call, "method");
    }
    let Some(len) = head.content_length else {
        return fail(server.error(411, "Content-Length required"), call, "length");
    };
    if len > MAX_BODY_BYTES {
        return fail(server.error(413, "request body too large"), call, "too_large");
    }
    let mut body = vec![0u8; len];
    match tokio::time::timeout(opts.read_timeout, reader.read_exact(&mut body)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return fail(server.error(400, &e.to_string()), call, "malformed"),
        Err(_) => return fail(server.error(408, "request body timed out"), call, "timeout"),
    }
    if head.path == TOKENS_REFRESH_PATH {
        // The one route whose answer waits out a captain-side probe run
        // (#13943): served async, so the probe runs on the blocking pool
        // and never sits on a runtime worker.
        return server.tokens_refresh(&host, &body).await;
    }
    server.handle(&host, &head.path, &body)
}

/// Run the accept loop on `listener`. Returns only on a fatal `accept`
/// error; a failed connection never ends the loop.
pub async fn run<I: Identity>(
    listener: TcpListener,
    server: Arc<Server<I>>,
    opts: Options,
) -> Result<()> {
    let permits = Arc::new(Semaphore::new(opts.max_connections.max(1)));
    loop {
        let (mut stream, peer) = listener.accept().await?;
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            let reply = server.error(503, "too many connections");
            tokio::spawn(async move {
                let _ = write_reply(&mut stream, &reply).await;
            });
            continue;
        };
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            serve_connection(stream, peer, server, opts).await;
            drop(permit);
        });
    }
}

/// Spawn the queue's feed (§10.1, §10.2): pull the change stream every
/// `active.change_poll` and re-read the repos it names; every
/// `queueRefreshSecs` re-read the whole worklist, ETag-conditionally. A
/// failed pull or read leaves the queue as it was (the failure mode is
/// staleness, never a wrong entry). Cursors are in memory: a restart
/// baselines every repo and waits for the first full refresh.
///
/// `root` is the captain's own workspace. Its trust rules are resolved with
/// every worklist read and classify the whole queue (#17660): the fleet's
/// Apps, its admin roster and a row's own `author_association` hold for every
/// repo. `forge.trustedCommenters` is this workspace's alone, so a repo whose
/// worker reads a different list can disagree with the captain about one
/// issue. The worker's own classification decides what it spawns: it does
/// not take an offer for an item its own rules pass.
pub fn spawn_queue_feed<I: Identity>(
    server: Arc<Server<I>>,
    active: crate::forge_mirror::Active,
    http: reqwest::Client,
    origin: String,
    root: PathBuf,
) -> tokio::task::JoinHandle<()> {
    use crate::discovery::mirror::MirrorBackend;
    use crate::forge_mirror::wake::{self, Cursors};

    tokio::spawn(async move {
        let active = Arc::new(active);
        // Two backends, two ETags: a change-driven read applies only the repos
        // the stream named, so it must not consume the `200` the full refresh
        // is owed (a lossy stream would otherwise leave the rest stale on `304`).
        let change_backend = Arc::new(Mutex::new(MirrorBackend::default()));
        let full_backend = Arc::new(Mutex::new(MirrorBackend::default()));
        let mut cursors = Cursors::new(&origin);
        let mut repos: Vec<String> = Vec::new();
        let mut tick = tokio::time::interval(active.change_poll.max(Duration::from_secs(1)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let mut changed: BTreeSet<String> = BTreeSet::new();
            let mut full = server.queue_refresh_due() || repos.is_empty();
            if !repos.is_empty() {
                let (nudge, result) = wake::pass(&http, &active, &repos, &mut cursors).await;
                if let Err(e) = result {
                    log::warn!("fleet-dispatch: queue change pull failed: {e}");
                }
                changed = nudge.repos;
                // A truncated or reset cursor may have missed changes.
                full |= nudge.missed;
            }
            if !full && changed.is_empty() {
                continue;
            }
            let backend = if full { &full_backend } else { &change_backend };
            let (active_r, backend_r) = (Arc::clone(&active), Arc::clone(backend));
            let root_r = root.clone();
            let read = tokio::task::spawn_blocking(move || {
                let mut backend = backend_r
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let worklist = backend.fetch_from(&active_r, chrono::Utc::now());
                // File reads, so resolved here; as fresh as a worker's own
                // gather, which resolves its rules on every tick.
                (worklist, crate::comment_trust::TrustPolicy::for_root(&root_r))
            })
            .await;
            let Ok((worklist, trust)) = read else {
                log::warn!("fleet-dispatch: queue worklist read task failed");
                continue;
            };
            server.set_queue_trust(trust);
            server.feed_queue(&worklist, if full { None } else { Some(&changed) });
            if full {
                repos = worklist.slugs();
            }
        }
    })
}

/// The effective-config key for the queue's full-refresh period (§13.4).
pub const QUEUE_REFRESH_KEY: &str = "fleetDispatch.queueRefreshSecs";

/// The queue's full-refresh period from `effective`, and a warning when the
/// value is unusable. Absent is the default silently; a non-integer or `0`
/// falls back to the default with the warning. Pure.
#[must_use]
pub fn queue_refresh_in(effective: &serde_json::Value) -> (Duration, Option<String>) {
    let default = Duration::from_secs(DEFAULT_REFRESH_SECS);
    let Some(raw) = crate::config_resolver::get_path(effective, QUEUE_REFRESH_KEY) else {
        return (default, None);
    };
    match raw.as_u64().filter(|secs| *secs > 0) {
        Some(secs) => (Duration::from_secs(secs), None),
        None => (
            default,
            Some(format!(
                "{QUEUE_REFRESH_KEY} = {raw} must be a positive whole number of seconds; \
                 using {DEFAULT_REFRESH_SECS}"
            )),
        ),
    }
}

/// Start the captain's queue from `effective`: apply
/// `fleetDispatch.queueRefreshSecs`, build the mirror from `forge.mirror`
/// (key read through `read_key`) and spawn [`spawn_queue_feed`], which
/// classifies under the trust rules of the captain's workspace `root`. The
/// caller owns the handle for the process lifetime. An unset or unusable
/// mirror logs a warning and leaves the queue off; it is never a startup
/// failure.
pub fn start_queue_feed<I: Identity>(
    server: &Arc<Server<I>>,
    effective: &serde_json::Value,
    root: &Path,
    read_key: &crate::forge_mirror::KeyReader<'_>,
) -> Option<tokio::task::JoinHandle<()>> {
    let (refresh, warning) = queue_refresh_in(effective);
    if let Some(warning) = warning {
        log::warn!("fleet-dispatch: {warning}");
    }
    server.set_queue_refresh(refresh);
    let active = match crate::forge_mirror::build_active(effective, read_key) {
        Ok(Some(active)) => active,
        Ok(None) => {
            log::warn!("fleet-dispatch: forge.mirror is unset; the fleet queue stays empty");
            return None;
        }
        Err(e) => {
            log::warn!("fleet-dispatch: the mirror key could not be read ({e}); the fleet queue stays empty");
            return None;
        }
    };
    let http = match crate::forge_mirror::client::build_http() {
        Ok(http) => http,
        Err(e) => {
            log::warn!("fleet-dispatch: no mirror HTTP client ({e}); the fleet queue stays empty");
            return None;
        }
    };
    let origin = active.base_url.clone();
    Some(spawn_queue_feed(Arc::clone(server), active, http, origin, root.to_path_buf()))
}

/// Spawn the expiry/counter sweep and the roster reload.
pub fn spawn_maintenance<I: Identity>(
    server: Arc<Server<I>>,
    source: Arc<dyn RosterSource>,
    opts: Options,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reconciliation = tokio::task::JoinSet::new();
        // At most one burst-definition reload in flight.
        let mut reloads = tokio::task::JoinSet::new();
        let mut sweep = tokio::time::interval(opts.sweep_interval);
        let mut reload = tokio::time::interval(opts.roster_reload);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first reload tick fires at once; the roster was just loaded.
        reload.tick().await;
        loop {
            tokio::select! {
                _ = sweep.tick() => {
                    server.sweep();
                    // The captain's burst calendar (#17559): inline with the
                    // sweep, so two ticks never overlap on the ledger.
                    server.schedule_bursts_at(wall_now());
                    // At most one writer, even when several roots are locked.
                    // Heartbeat replies and sweeps can proceed during a slow write.
                    if let Some(Err(error)) = reconciliation.try_join_next() {
                        log::warn!("fleet-dispatch: Codex release reconciliation failed: {error}");
                    }
                    if server.codex_health.is_some() && reconciliation.is_empty() {
                        let server = Arc::clone(&server);
                        reconciliation.spawn_blocking(move || server.reconcile_codex_releases());
                    }
                }
                _ = reload.tick() => {
                    let source = Arc::clone(&source);
                    match tokio::task::spawn_blocking(move || source.load()).await {
                        Ok(Ok(roster)) => server.set_roster(roster),
                        Ok(Err(e)) => log::warn!(
                            "fleet-dispatch: roster reload failed, keeping the last good one: {e:#}"
                        ),
                        Err(e) => log::warn!("fleet-dispatch: roster reload task failed: {e}"),
                    }
                    // The burst definition rides the same cadence (#17559):
                    // a finished read is reaped first, so every reload tick
                    // starts a fresh one, and a slow store read never stacks
                    // behind another (at most one in flight) or blocks the
                    // loop — that tick is skipped, not queued.
                    while let Some(done) = reloads.try_join_next() {
                        if let Err(e) = done {
                            log::warn!("fleet-dispatch: burst definition reload task failed: {e}");
                        }
                    }
                    if server.has_burst_scheduler() && reloads.is_empty() {
                        let server = Arc::clone(&server);
                        reloads.spawn_blocking(move || server.reload_burst_definition());
                    }
                }
            }
        }
    })
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
