//! The worker side of fleet dispatch (#12450; design
//! `docs/design/fleet-captain-dispatch.md`).
//!
//! A worker in fleet mode asks one arbiter, the captain's fleet-dispatch
//! server, before it claims an item on the forge. The forge lease stays the
//! only ownership record; the server only keeps two hosts from racing for
//! the same item, so a lost race costs no writer call.
//!
//! # Flag
//!
//! `fleetDispatch.enabled` (bool) and `fleetDispatch.url` in the effective
//! config, normally the per-host tier fleet-gitops renders. Fleet dispatch
//! is a property of the host, not of a repo, so the flag is read from the
//! daemon's own workspace ([`set_host_root`]), whose host-local tier
//! (`<daemon workspace>/.loom-local/local.json`) carries it, whichever
//! managed repo the step is for ([`host_endpoint`], #12493). Before the
//! daemon names its workspace (tests, a step spawned outside the daemon)
//! the caller's root stands in. Both keys are read fresh on every use, so
//! they are live-reloadable; each change of the answer is logged once at
//! INFO. With the flag off (the default) nothing here makes a call, emits a
//! span or changes a budget: dispatch is exactly what it was.
//!
//! # The claim
//!
//! The step spawn asks [`claim`] before its forge pre-claim, and before the
//! Builder's landed check, which is a forge read too:
//!
//! - **grant**: today's path runs unchanged. The assignment id rides the
//!   `loom.dispatch.step` span (`loom.assignment.id`); a refusal further on
//!   (a pre-check, a forge `claim_lost`) sends [`refuse`] with that refusal's
//!   token, and the step's end sends [`release`] with its outcome class.
//! - **refusal** (`held`, `not_eligible`, `cap`, `cooldown`, `unchanged`,
//!   `write_held`): the step is refused with no forge call at all, a pass
//!   for the tick.
//! - **`grace`** (the server just started): this one claim takes today's
//!   path, and it does not count toward fallback.
//! - **no answer** (unreachable, a timeout, a non-2xx, a malformed body):
//!   this one claim takes today's path, and the failure counts toward
//!   fallback ([`fallback`]). A `403` (this host's tailnet node is not
//!   mapped to its `host_id`) is such a failure, logged at ERROR.
//!
//! A **content-creation block** (#17575): when the forge pre-claim's lease
//! comment is refused because GitHub blocked content creation, the step is
//! refused `content_creation_blocked` and its [`refuse`] tells the captain,
//! which holds every host's claim (`write_held`) until the block lifts and
//! one probe write lands; this host leaves the draw for the rest of the tick
//! either way.
//!
//! A **deferred lease comment** (#17576, the operator's `defer-write`
//! ruling): a merge, a review or a fix starts on the captain's grant while
//! that gate stands. [`claim`] asks with `defer_lease` for such a step, and
//! the grant comes back with [`Grant::lease_deferred`]: the step engine then
//! runs the claim's checks without the comment and spawns, and writes the
//! comment afterwards through the gate a direct write passes
//! ([`super::write_permit`]). An older captain never defers: it refuses
//! `write_held` as before, and the step waits.
//!
//! A step compared by input (#16722) sends its kind and the fingerprint its
//! draw computed with the claim, the grant keeps them, and [`release`] sends
//! them again when the run ended in one of the no-progress outcomes
//! [`release_carries_inputs`] lists, so the captain refuses the next claim
//! whose inputs are equal. A grant the captain offered through `next` still
//! posts its claim when the step has inputs: a `next` offer carries none,
//! and only the claim lets the captain compare.
//!
//! A step the provider rate-limited (#16601) releases with its relaunch wait
//! ([`release_with_relaunch`]): the captain keeps the item for this host
//! through the refused key's cooldown and pickup window, so the relaunch runs here, in
//! the worktree the refused launch left its edits in. The grant it waits
//! under is kept apart from the assignments (no step runs under it), and a
//! host that is lost frees it with everything else ([`release_all`]).
//!
//! [`release_carries_inputs`]: crate::step_dispatch::input_fingerprint::release_carries_inputs
//!
//! # Record-only claims (#18065)
//!
//! With `fleetDispatch.recordOnlyClaims` ([`RECORD_ONLY_KEY`], off by
//! default) a Curator or promotion claim asks `record_only`
//! ([`proto::record_only_step`]), and a grant answered so is the whole claim:
//! the step engine runs the claim's checks, records the fact beside the
//! step's lease file ([`crate::pr_lease_reap::mark_record_only`]) and writes
//! no lease comment. Such a claim **does not fail open**: in fallback, with
//! no usable answer, or on `grace` it answers [`Ask::Wait`] and the step
//! waits, since a claim taken without the captain could not be seen by the
//! host that holds the item. An older captain ignores the field, so its grant
//! is backed by a lease comment as before.
//!
//! # Burst
//!
//! Every answer that carries one — the heartbeat, a claim, a work request —
//! says whether a burst is running on the captain (#17558), and the worker's
//! overlay follows the latest ([`overlay::apply_answer`]): so a burst reaches a
//! host by its next answer, with or without a claim for any target. A call
//! that gets no answer sets the overlay aside at once ([`overlay::contact_failed_at`]);
//! the dispatch fallback below is untouched by either.
//!
//! # Work requests
//!
//! [`request_next`] asks the captain for assignments for the host's free
//! slots (`/v1/next`, #12817); [`super::request`] decides *when* (on newly
//! available capacity, with capped jittered backoff on empty answers, never
//! a fixed period). An assignment is a [`Candidate`]: the step tick keeps its grant ([`offer`]), draws it through its gates first, and the spawn's [`claim`] takes the grant instead of asking again; an offer no claim took goes back with [`decline_offered`].
//!
//! # Heartbeat
//!
//! Each registry's reaper tick (30 s by default) records its repo's live steps
//! ([`on_reaper_tick`]); at most one heartbeat per [`HEARTBEAT_GAP`] goes out
//! for the whole host, carrying every repo's live steps, the free slots and
//! the runnable roles the last step tick noted ([`note_capacity`]). In
//! fallback the heartbeat is the probe that ends it. The answer may carry the
//! captain's token-pool probe snapshot (#13942), which the worker stores
//! beside its pool as the fleet sidecar for the evidence readers
//! ([`crate::tokens_pool::fleet_probe`]) — absent on an old captain or an
//! unreachable one, where the worker keeps its own evidence untouched.
//!
//! If a repo's reaper stops refreshing its live set for longer than
//! [`live_stale_after`], the next tick of any other repo drops it from the
//! heartbeat and releases its grants as `failed`. Otherwise each heartbeat
//! would renew those steps and keep their items `held` until the daemon
//! restarts. The captain's TTL backstop (spec §5.4, §6) only fires on rows
//! nobody renews.
//!
//! The heartbeat also carries this host's live Codex account holds upward,
//! and merges the fleet's back into `account-health.json` under a
//! never-narrows rule (#15091) — same host-root resolution as the snapshot,
//! same absent-field tolerance on an old peer.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::client::{self, CallError, CallFacts};
use super::fallback::{self, Hysteresis, Mode, Transition};
use super::proto::{
    self, AckResponse, ClaimRequest, ClaimResponse, HeartbeatRequest, HeartbeatResponse,
    HeldRequest, HeldState, LiveStep, NextRequest, NextResponse, ParkEndCause, ParkEndedRequest,
    RefusalReason, RefuseRequest, ReleaseRequest,
};
use super::table::Inputs;
use crate::fleet_burst::overlay;
use crate::step_role::StepRole;
use crate::work_finder::step_item::Step;

/// The flag.
pub const ENABLED_KEY: &str = "fleetDispatch.enabled";
/// The server's base URL (`http://<captain tailnet address>:<port>`).
pub const URL_KEY: &str = "fleetDispatch.url";
/// The switch (#18065): Curator and promotion claims run on the captain's
/// record alone. Off by default; read fresh on every claim from the same
/// config as [`ENABLED_KEY`], and without effect when that is off.
pub const RECORD_ONLY_KEY: &str = "fleetDispatch.recordOnlyClaims";

/// This binary's version (`MAJOR.MINOR.PATCH`), as every claim and release
/// names it (#17966): the captain ends a hold a worker caused for a claim
/// from a newer daemon. A build whose version does not parse is sent as is,
/// and the captain keeps to time alone.
pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The least time between two heartbeats from this host. A little under the
/// reaper's 30 s, so every reaper round sends one even with jitter, while
/// the reapers of a host's other repos in the same round do not.
pub const HEARTBEAT_GAP: Duration = Duration::from_secs(25);

/// The floor of how long a repo's live set stands without a refresh: three
/// default reaper periods (30 s each). Past it the repo's reaper is taken to
/// be gone (module docs). A longer configured reaper interval raises the
/// bar, see [`live_stale_after`].
pub const LIVE_STALE_AFTER: Duration = Duration::from_secs(90);

/// How long a live set stands without a refresh for a reaper ticking every
/// `reaper_interval`: three periods, never under [`LIVE_STALE_AFTER`]. A
/// fixed 90 s would age out a running step's repo between ticks once
/// `LOOM_SWEEP_REAPER_INTERVAL_SECS` exceeds it, and release its grant
/// `failed` while the step is live.
#[must_use]
pub fn live_stale_after_for(reaper_interval: Duration) -> Duration {
    reaper_interval.saturating_mul(3).max(LIVE_STALE_AFTER)
}

/// [`live_stale_after_for`] the effective (env-configured) reaper interval.
fn live_stale_after() -> Duration {
    live_stale_after_for(crate::sweep_registry::reaper::resolve_reaper_interval())
}

/// The server URL when `root`'s effective config enables fleet dispatch.
/// The dispatch paths ask [`host_endpoint`], which reads the host's tier.
#[must_use]
pub fn endpoint(root: &Path) -> Option<String> {
    let effective = crate::config_resolver::resolve_without_burst(root);
    endpoint_in(&effective)
}

/// [`endpoint`] over an already-resolved config. Pure.
#[must_use]
pub fn endpoint_in(effective: &Value) -> Option<String> {
    use crate::config_resolver::get_path;
    let enabled = get_path(effective, ENABLED_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return None;
    }
    let url = get_path(effective, URL_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())?;
    Some(url.trim_end_matches('/').to_string())
}

/// Whether this host takes Curator and promotion claims on the captain's
/// record alone ([`RECORD_ONLY_KEY`]): in fleet mode, with the switch on.
#[must_use]
pub fn record_only_enabled(root: &Path) -> bool {
    host_endpoint(root).is_some()
        && crate::config_resolver::get_path(
            &crate::config_resolver::resolve_without_burst(&dispatch_root(root)),
            RECORD_ONLY_KEY,
        )
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Name the daemon's own workspace root: the root whose effective config
/// (its host-local tier above all) says whether this host is in fleet mode
/// (#12493). Called once at daemon startup; a later call replaces it.
pub fn set_host_root(root: &Path) {
    state().host_root = Some(root.to_path_buf());
}

fn dispatch_root(root: &Path) -> PathBuf {
    state()
        .host_root
        .clone()
        .unwrap_or_else(|| root.to_path_buf())
}

/// The server URL when this host is in fleet mode: [`endpoint`] of the
/// daemon workspace ([`set_host_root`]), or of `root` before one is named.
/// Read fresh on every call, so a flag flipped in the host tier takes effect
/// on the next claim, tick or heartbeat. A change of the answer (on, off, a
/// new URL) is logged once at INFO, so a host whose flag does not resolve
/// where it was set shows in its log.
#[must_use]
pub fn host_endpoint(root: &Path) -> Option<String> {
    let source = dispatch_root(root);
    let url = endpoint(&source);
    overlay::observe_endpoint(&source, url.as_deref());
    let mut s = state();
    if s.announced != url {
        match &url {
            Some(url) => log::info!(
                "fleet_dispatch: fleet mode is on for this host (captain {url}, from {}'s \
                 effective config); claims ask the captain first (#12493)",
                source.display()
            ),
            None if s.announced.is_some() => log::info!(
                "fleet_dispatch: fleet mode is off for this host ({}'s effective config); \
                 claiming without the captain (#12493)",
                source.display()
            ),
            None => {}
        }
        s.announced.clone_from(&url);
    }
    url
}

/// A grant, carried from the claim to its `refuse` or `release`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub assignment_id: String,
    url: String,
    repo: String,
    item: u64,
    step: String,
    /// The assignment this grant replaces, when the captain named one
    /// (#12875).
    pub lineage: Option<GrantLineage>,
    /// The kind and inputs the claim sent (#16722), for the release. Boxed:
    /// most grants have none, and [`Ask`] carries a grant by value.
    inputs: Option<Box<Inputs>>,
    /// #17576: the captain granted this claim through a closed write gate,
    /// so the step starts without its lease comment and the worker writes
    /// the comment afterwards.
    lease_deferred: bool,
    /// #18065: the grant is the whole claim; no lease comment is written.
    record_only: bool,
}

impl Grant {
    /// #18065: this grant is the whole claim.
    #[must_use]
    pub fn record_only(&self) -> bool {
        self.record_only
    }

    /// #17576: this grant deferred its lease comment.
    #[must_use]
    pub fn lease_deferred(&self) -> bool {
        self.lease_deferred
    }
}

/// What a grant says about the attempt it replaces (#12875): the
/// `loom.dispatch.attempt`, `loom.dispatch.prev_assignment_id` and
/// `loom.dispatch.prev_end` of the step's span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantLineage {
    pub attempt: u32,
    pub prev_assignment_id: String,
    pub prev_end: String,
}

/// What the captain said about one claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// Fleet dispatch is off for this workspace.
    Off,
    /// No usable answer, `grace`, or this host is in fallback: take today's
    /// path.
    FailOpen,
    Granted(Grant),
    Refused(RefusalReason, Refusal),
    /// #18065: a record-only claim got no grant and may not proceed without
    /// one; the token says why (`captain_grace`, `captain_unanswered`).
    Wait(&'static str),
}

/// [`Ask::Wait`]'s token for a captain that gave no usable answer, or a host
/// in fallback (#18065).
pub const WAIT_UNANSWERED: &str = "captain_unanswered";
/// [`Ask::Wait`]'s token for a captain in its start-up grace window (#18065).
pub const WAIT_GRACE: &str = "captain_grace";

/// What a claim refusal said beyond its reason (#12707).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refusal {
    /// The host holding the item, when the captain named one.
    pub held_by: Option<String>,
    /// Seconds before asking again is worthwhile.
    pub retry_after_s: Option<u64>,
    /// The step whose run armed the hold behind the refusal, when the captain
    /// named one this build knows (#17408).
    pub hold_kind: Option<Step>,
    /// The releasing daemon version a worker-caused hold is bound to.
    pub hold_daemon_version: Option<crate::install_compat::Version>,
}

/// The `loom.dispatch.step` reason of a captain refusal: a closed token.
#[must_use]
pub fn refusal_token(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::Held => "captain_held",
        RefusalReason::Grace => "captain_grace",
        RefusalReason::NotEligible => "captain_not_eligible",
        // A captain built from #12864 on never sends `cap`; kept so this
        // worker still reads an older captain in a mixed-version fleet.
        RefusalReason::Cap => "captain_cap",
        RefusalReason::Cooldown => "captain_cooldown",
        // #16722: the item's inputs equal those of the last no-progress run
        // of its kind; no session launches.
        RefusalReason::Unchanged => "skipped_unchanged",
        // #17575: the fleet-wide hold on content-creating writes stands; no
        // forge call ran.
        RefusalReason::WriteHeld => "captain_write_held",
        // #17578: the writer identity's content-creation budget has no
        // permit for the lease comment; no forge call ran.
        RefusalReason::WriteQueued => "captain_write_queued",
        RefusalReason::Other => "captain_refused",
    }
}

#[derive(Debug)]
struct Assigned {
    root: PathBuf,
    grant: Grant,
    /// When the step was noted spawned: ages out a grant whose repo never
    /// recorded a live set (for example, if its reaper never ticked).
    since: Instant,
}

/// One repo's live steps (by sweep id) and when its reaper last wrote them.
#[derive(Debug)]
struct LiveSet {
    refreshed: Instant,
    steps: Vec<(String, LiveStep)>,
}

#[derive(Debug, Default)]
struct State {
    /// The daemon's own workspace root ([`set_host_root`]).
    host_root: Option<PathBuf>,
    /// The endpoint [`host_endpoint`] last logged.
    announced: Option<String>,
    hysteresis: Hysteresis,
    /// Why the current fallback began (a failed call's token).
    entry_reason: &'static str,
    /// Live granted steps, by sweep id.
    assignments: HashMap<String, Assigned>,
    /// Each repo's live steps at its last reaper tick.
    live_by_root: HashMap<PathBuf, LiveSet>,
    /// `(free_slots, roles_ok)` at the last step tick.
    capacity: Option<(u32, Vec<String>)>,
    /// Positive captain retry intervals, shared by every workspace on this worker.
    local_role_holds: HashMap<&'static str, Instant>,
    last_heartbeat: Option<Instant>,
    /// The `server_epoch` of the last `next` answer (#12817).
    next_epoch: Option<String>,
    /// Grants the captain offered in answer to a `next` that no claim has
    /// consumed yet (#12817).
    offered: Vec<Grant>,
    /// Items the captain ordered this host to park (#13919), by the repo
    /// root of the step whose release it answered. The reaper tick drains
    /// them ([`take_park_orders`]).
    park_orders: HashMap<PathBuf, Vec<u32>>,
    /// #16601: the grants whose `rate_limited` release asked the captain to
    /// keep the item for this host until the refused key is selectable
    /// again, by assignment id. No step runs under them, so they are not
    /// assignments. The reaper prunes them at their deadlines. A lost host
    /// frees its remaining reservations through [`release_all`].
    relaunch_holds: HashMap<String, (Instant, Grant)>,
}

impl State {
    fn reserve_relaunch(&mut self, grant: &Grant, wait: u64) {
        let until = Instant::now() + super::table::relaunch_hold_duration(wait);
        self.relaunch_holds
            .insert(grant.assignment_id.clone(), (until, grant.clone()));
    }

    fn prune_relaunch_holds(&mut self, now: Instant) {
        self.relaunch_holds.retain(|_, (until, _)| *until > now);
    }
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record one call's outcome in the hysteresis; the mode after it. A `403`
/// is a failure like any other, and it is logged at ERROR: the server does
/// not map this host's tailnet node to its `host_id`, a fleet config error
/// that must be loud (#12450 refinement 7).
pub(super) fn observe(ok: bool, failure: Option<&CallError>) -> Mode {
    if let Some(CallError::Status(403)) = failure {
        log::error!(
            "fleet_dispatch: the captain refused this host's identity (HTTP 403): its tailnet \
             node is not mapped to host_id {} in the fleet config; claiming without the captain",
            host_id()
        );
    }
    let mut s = state();
    match s.hysteresis.observe(ok, Instant::now()) {
        Some(Transition::Entered) => {
            let reason = failure.map_or("unknown", CallError::token);
            s.entry_reason = reason;
            log::warn!(
                "fleet_dispatch: {} calls in a row failed (last: {reason}); claiming without \
                 the captain, at the reduced fallback budget, until it answers for {}s (#12450)",
                fallback::ENTER_AFTER_FAILURES,
                fallback::LEAVE_AFTER.as_secs()
            );
        }
        Some(Transition::Left) => {
            log::info!("fleet_dispatch: the captain answered steadily; fallback ends (#12450)");
        }
        None => {}
    }
    s.hysteresis.mode()
}

/// The current mode.
#[must_use]
pub fn mode() -> Mode {
    state().hysteresis.mode()
}

pub(super) fn host_id() -> String {
    crate::host_identity::host_identity()
}

/// `owner/name` of `root`, without a forge call.
pub(crate) fn repo_of(root: &Path) -> String {
    crate::observability::ops::dispatch_facts::repo_for_root(root)
        .unwrap_or_else(|| crate::host_identity::repo_slug(root))
}

/// A claim answer, typed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// `(assignment_id, lineage, lease_deferred, record_only)`.
    Granted(String, Option<GrantLineage>, bool, bool),
    Refused(RefusalReason, Refusal),
}

/// Read a claim answer; `None` for a grant with no `assignment_id` (a
/// malformed answer, read as a failed call). A refusal with no reason reads
/// as [`RefusalReason::Other`]. Pure.
fn decide(r: &ClaimResponse) -> Option<Decision> {
    if r.granted {
        let id = r.assignment_id.clone().filter(|id| !id.is_empty())?;
        // All three or none: a partial answer names no attempt.
        let lineage = match (r.attempt, &r.prev_assignment_id, &r.prev_end) {
            (Some(attempt), Some(prev), Some(end)) if !prev.is_empty() => Some(GrantLineage {
                attempt,
                prev_assignment_id: prev.clone(),
                prev_end: end.clone(),
            }),
            _ => None,
        };
        Some(Decision::Granted(id, lineage, r.lease_deferred, r.record_only))
    } else {
        Some(Decision::Refused(
            r.reason.unwrap_or(RefusalReason::Other),
            Refusal {
                held_by: r.held_by.clone().filter(|h| !h.is_empty()),
                retry_after_s: r.retry_after_s,
                hold_daemon_version: r
                    .hold_daemon_version
                    .as_deref()
                    .and_then(crate::install_compat::Version::parse),
                hold_kind: r
                    .hold_kind
                    .as_deref()
                    .and_then(|kind| serde_json::from_value(kind.into()).ok()),
            },
        ))
    }
}

/// Ask the captain whether this host may claim `item` for `role` in `root`
/// (module docs), sending `inputs` when the step has them (#16722). Blocks
/// for at most about [`client::CALL_TIMEOUT`]. With `defer`, the host asks to
/// start the step without its lease comment if the captain's write gate
/// stands (#17576): the caller sends it only for a step that can
/// ([`proto::defers_lease`]) and needs no lease comment before it starts.
#[must_use]
pub fn claim(root: &Path, item: u32, role: StepRole, inputs: Option<&Inputs>, defer: bool) -> Ask {
    let Some(url) = host_endpoint(root) else {
        return Ask::Off;
    };
    let record_only = proto::record_only_step(role.as_str()) && record_only_enabled(root);
    if mode() == Mode::Fallback {
        return if record_only {
            Ask::Wait(WAIT_UNANSWERED)
        } else {
            Ask::FailOpen
        };
    }
    let request = ClaimRequest {
        host_id: host_id(),
        repo: repo_of(root),
        item: u64::from(item),
        step: role.as_str().to_string(),
        defer_lease: defer.then_some(true),
        fingerprint: inputs.map(|i| i.fingerprint.clone()),
        kind: inputs.map(|i| i.kind.clone()),
        daemon_version: Some(DAEMON_VERSION.to_string()),
        record_only: record_only.then_some(true),
    };
    // The captain already granted this item in answer to a `next`: the grant
    // stands in for the claim, and the step goes on through the same gates,
    // live pre-check and forge pre-claim as any other (#12817). A step with
    // inputs still asks, so the captain can compare them (#16722); the offer
    // stands if that ask gets no answer. The captain answers its own row's
    // re-claim with the same assignment, renewed, or refuses `unchanged` and
    // ends the row itself.
    if let Some(mut grant) = take_offered(&request.repo, request.item, &request.step) {
        if inputs.is_none() {
            return Ask::Granted(grant);
        }
        grant.inputs = inputs.cloned().map(Box::new);
        return match ask(root, url, request, role, inputs) {
            Ask::FailOpen | Ask::Off => Ask::Granted(grant),
            Ask::Wait(token) => {
                refuse(&grant, token);
                Ask::Wait(token)
            }
            answered => answered,
        };
    }
    ask(root, url, request, role, inputs)
}

/// Post `request` to the captain at `url` and read its answer (module docs).
/// `root` is the workspace the claim is for: the answer's burst state applies
/// to it (#17558).
fn ask(
    root: &Path,
    url: String,
    request: ClaimRequest,
    role: StepRole,
    inputs: Option<&Inputs>,
) -> Ask {
    let item = request.item;
    let record_only_asked = request.record_only == Some(true);
    let started = Instant::now();
    let answer = client::post_blocking::<_, ClaimResponse>(&url, proto::CLAIM_PATH, &request)
        .and_then(|r| {
            let decision = decide(&r)
                .ok_or_else(|| CallError::Malformed("a grant with no assignment_id".into()))?;
            Ok((r.server_epoch.clone(), r.burst, decision))
        });
    let mut facts = CallFacts {
        endpoint: proto::CLAIM_PATH,
        latency: started.elapsed(),
        repo: Some(request.repo.clone()),
        item: Some(request.item),
        step: Some(request.step.clone()),
        ..CallFacts::default()
    };
    let ask = match answer {
        Ok((epoch, burst, decision)) => {
            // #17558: a grant, a refusal and `grace` are all answers.
            overlay::apply_answer(&dispatch_root(root), &url, burst);
            match decision {
                Decision::Granted(assignment_id, lineage, lease_deferred, record_only) => {
                    observe(true, None);
                    facts.status = Some(200);
                    facts.result = client::RESULT_GRANTED;
                    facts.server_epoch = Some(epoch);
                    facts.assignment_id = Some(assignment_id.clone());
                    if lease_deferred {
                        log::info!(
                            "fleet_dispatch: claim of {} #{item} granted with its lease comment \
                             deferred (#17576)",
                            request.repo
                        );
                    }
                    Ask::Granted(Grant {
                        assignment_id,
                        url,
                        repo: request.repo,
                        item: request.item,
                        step: request.step,
                        lineage,
                        inputs: inputs.cloned().map(Box::new),
                        lease_deferred,
                        record_only,
                    })
                }
                Decision::Refused(reason, refusal) => {
                    // `grace` is expected after every captain roll: it neither
                    // counts as a failure nor resets one (spec §9.1).
                    if reason != RefusalReason::Grace {
                        observe(true, None);
                    }
                    facts.status = Some(200);
                    facts.result = client::RESULT_REFUSED;
                    facts.reason = Some(reason.as_str().to_string());
                    facts.server_epoch = Some(epoch);
                    facts.held_by.clone_from(&refusal.held_by);
                    facts.retry_after_s = refusal.retry_after_s;
                    facts.hold =
                        matches!(reason, RefusalReason::Cooldown | RefusalReason::Unchanged);
                    if reason == RefusalReason::NotEligible {
                        if let Some(until) = refusal
                            .retry_after_s
                            .filter(|secs| *secs > 0)
                            .and_then(|secs| Instant::now().checked_add(Duration::from_secs(secs)))
                        {
                            let mut state = state();
                            let hold = state
                                .local_role_holds
                                .entry(role.role_name())
                                .or_insert(until);
                            *hold = (*hold).max(until);
                        }
                    }
                    if reason == RefusalReason::Grace && record_only_asked {
                        Ask::Wait(WAIT_GRACE)
                    } else if reason == RefusalReason::Grace {
                        Ask::FailOpen
                    } else {
                        Ask::Refused(reason, refusal)
                    }
                }
            }
        }
        Err(e) => {
            observe(false, Some(&e));
            // #17558: no answer confirms nothing.
            overlay::contact_failed_at(&dispatch_root(root), &url);
            facts.status = e.status();
            facts.result = client::RESULT_ERROR;
            facts.reason = Some(e.token().to_string());
            let next = if record_only_asked {
                ("waiting", Ask::Wait(WAIT_UNANSWERED))
            } else {
                ("claiming as today", Ask::FailOpen)
            };
            log::info!(
                "fleet_dispatch: claim of {} #{item} got no answer ({e}); {}",
                request.repo,
                next.0
            );
            next.1
        }
    };
    client::record(&facts);
    ask
}

/// Send `body` to `path` without waiting; the answer feeds the hysteresis
/// and the call span.
fn send_detached<Req, Resp>(url: &str, path: &str, body: Req, facts: CallFacts)
where
    Req: serde::Serialize + Send + Sync + 'static,
    Resp: serde::de::DeserializeOwned + Send + 'static + Epoch,
{
    send_detached_then::<Req, Resp>(url, path, body, facts, |_| {}, |_| {});
}

/// [`send_detached`], also handing a good answer to `on_ok` and a failure
/// to `on_err`.
fn send_detached_then<Req, Resp>(
    url: &str,
    path: &str,
    body: Req,
    facts: CallFacts,
    on_ok: impl FnOnce(Resp) + Send + 'static,
    on_err: impl FnOnce(&CallError) + Send + 'static,
) where
    Req: serde::Serialize + Send + Sync + 'static,
    Resp: serde::de::DeserializeOwned + Send + 'static + Epoch,
{
    client::post_detached::<Req, Resp>(url, path, body, move |answer, latency| {
        let mut facts = CallFacts { latency, ..facts };
        match answer {
            Ok(resp) => {
                facts.status = Some(200);
                facts.result = client::RESULT_OK;
                facts.server_epoch = Some(resp.epoch().to_string());
                on_ok(resp);
                observe(true, None);
            }
            Err(e) => {
                observe(false, Some(&e));
                on_err(&e);
                facts.status = e.status();
                facts.result = client::RESULT_ERROR;
                facts.reason = Some(e.token().to_string());
            }
        }
        client::record(&facts);
    });
}

/// An answer's `server_epoch`.
trait Epoch {
    fn epoch(&self) -> &str;
}

impl Epoch for AckResponse {
    fn epoch(&self) -> &str {
        &self.server_epoch
    }
}

impl Epoch for HeartbeatResponse {
    fn epoch(&self) -> &str {
        &self.server_epoch
    }
}

/// The granted step was refused before it ran (a pre-check, or the forge
/// claim: `reason` is that refusal's token, `claim_lost` included).
pub fn refuse(grant: &Grant, reason: &str) {
    refuse_with_retry(grant, reason, None);
}

/// [`refuse`], carrying `retry_after_s` beside the token: a
/// `content_creation_blocked` refusal's `Retry-After` (#17575), which the
/// captain's hold lasts when GitHub named one. Every other refusal sends
/// none.
pub fn refuse_with_retry(grant: &Grant, reason: &str, retry_after_s: Option<u64>) {
    refuse_for_relaunch(grant, reason, retry_after_s, None);
}

pub(crate) fn refuse_for_relaunch(
    grant: &Grant,
    reason: &str,
    retry_after_s: Option<u64>,
    relaunch_in_s: Option<u64>,
) {
    let relaunch_in_s = relaunch_in_s.filter(|_| reason != proto::REFUSE_CLAIM_LOST);
    {
        let mut s = state();
        if let Some(wait) = relaunch_in_s {
            s.reserve_relaunch(grant, wait);
        } else {
            s.relaunch_holds.remove(&grant.assignment_id);
        }
    }
    let body = RefuseRequest {
        host_id: host_id(),
        assignment_id: grant.assignment_id.clone(),
        reason: reason.to_string(),
        retry_after_s,
        relaunch_in_s,
    };
    let facts = CallFacts {
        endpoint: proto::REFUSE_PATH,
        reason: Some(reason.to_string()),
        repo: Some(grant.repo.clone()),
        item: Some(grant.item),
        step: Some(grant.step.clone()),
        assignment_id: Some(grant.assignment_id.clone()),
        ..CallFacts::default()
    };
    send_detached::<_, AckResponse>(&grant.url, proto::REFUSE_PATH, body, facts);
}

/// The granted step `sweep_id` in `root` is running: list it until it ends.
pub fn note_spawned(root: &Path, sweep_id: &str, grant: Grant) {
    let mut s = state();
    // #16601: the relaunch's own grant (the captain re-granted the held row)
    // ends the hold it waited in.
    s.relaunch_holds.remove(&grant.assignment_id);
    s.assignments.insert(
        sweep_id.to_string(),
        Assigned {
            root: root.to_path_buf(),
            grant,
            since: Instant::now(),
        },
    );
}

/// Step `sweep_id` ended with `outcome` (its release token) and, when its
/// outcome line named one, `reason`: release its assignment, if it had one,
/// with the inputs it observed when the outcome is a no-progress one that
/// carries them ([`release_inputs`], #16722). A no-op for a step the captain
/// never granted.
pub fn release(sweep_id: &str, outcome: &str, reason: Option<&str>) {
    release_with_gate(sweep_id, outcome, reason, None);
}

/// [`release`] for a Champion step whose outcome line named its gate beside
/// the outcome word (#12715): `gate` decides whether a `requeued` wait sends
/// the claim's inputs, since only a wait that ends on an input the
/// fingerprint reads does ([`release_inputs`]).
pub fn release_with_gate(sweep_id: &str, outcome: &str, reason: Option<&str>, gate: Option<&str>) {
    release_with_relaunch(sweep_id, outcome, reason, gate, None);
}

/// [`release_with_gate`] for a step the provider rate-limited (#16601):
/// `relaunch_in_s` is how long the captain is to keep the item for this
/// host — until the refused key is selectable again — so the relaunch runs
/// here, in the worktree the refused launch left, and no other host draws
/// the item meanwhile. `None` on every other release.
///
/// `gate` rides the release beside `outcome` (#17966): a Champion stop at
/// a gate the worker caused (`facts_unread`, `pin_missing`, ...) then holds
/// its triple for the captain's first rung only, ends for a newer daemon,
/// and never climbs.
pub fn release_with_relaunch(
    sweep_id: &str,
    outcome: &str,
    reason: Option<&str>,
    gate: Option<&str>,
    relaunch_in_s: Option<u64>,
) {
    let assigned = {
        let mut s = state();
        let Some(assigned) = s.assignments.remove(sweep_id) else {
            return;
        };
        if outcome == super::table::RATE_LIMITED_OUTCOME {
            if let Some(wait) = relaunch_in_s {
                s.reserve_relaunch(&assigned.grant, wait);
            }
        }
        assigned
    };
    let inputs = release_inputs(assigned.grant.inputs.as_deref(), outcome, reason, gate).and_then(
        |mut inputs| {
            if inputs.kind == "doctor" {
                let journal =
                    crate::observability::pick_journal::peek_step(&assigned.root, sweep_id);
                apply_doctor_proofs(
                    &mut inputs,
                    &journal,
                    &assigned.grant.repo,
                    assigned.grant.item,
                )?;
            }
            Some(inputs)
        },
    );
    // A later release of this hold can end its timer. Keep other no-ops
    // and independent failure cooldowns distinct.
    let outcome = if outcome == "noop"
        && reason == Some("held")
        && assigned.grant.step == StepRole::ChampionMerge.as_str()
    {
        super::table::CHAMPION_HELD
    } else {
        outcome
    };
    send_release(&assigned.grant, outcome, gate, inputs, Some(assigned.root), relaunch_in_s);
}

/// Add only this dispatch's successful evidence posts for this repo, PR and
/// head. Missing receipts (including older roles) leave the retry timed.
fn apply_doctor_proofs(
    inputs: &mut Inputs,
    journal: &crate::observability::pick_journal::Journal,
    repo: &str,
    pr: u64,
) -> Option<()> {
    use crate::observability::pick_journal::JournalEntry;
    let reviewed = inputs.fingerprint.head.as_deref()?;
    let mut receipts: Vec<_> = journal
        .entries
        .iter()
        .filter_map(|entry| match entry {
            JournalEntry::DoctorProof {
                repo: posted_repo,
                pr: number,
                head,
                id,
                updated_at,
                body_digest,
            } if posted_repo.eq_ignore_ascii_case(repo) && *number == pr && head == reviewed => {
                Some((*id, updated_at.as_str(), body_digest.as_deref()))
            }
            _ => None,
        })
        .collect();
    if receipts.is_empty() {
        return None;
    }
    receipts.sort_unstable();
    receipts.dedup();
    for (id, edited, body_digest) in receipts {
        inputs
            .fingerprint
            .append_doctor_proof(id, edited, body_digest?)?;
    }
    Some(())
}

/// The inputs a release of `outcome` / `reason` sends: the claim's, only for
/// a no-progress ending its kind lists
/// ([`crate::step_dispatch::input_fingerprint::release_carries_inputs`]; a
/// Champion wait only at a gate an input ends, `gate`). Anything else (a
/// verdict, a failure, a peer's claim, a moved head, an unknown reason) sends
/// none, so its hold stays time-only. So does an ending that turns on CI
/// the claim did not itself see in the state the role reported
/// ([`crate::step_dispatch::input_fingerprint::release_ci_requirement`]): a
/// `ci_pending` wait drawn on a settled summary, or a Doctor's no-fix stop
/// beside CI that is not green. A sequencing wait needs the sequencing
/// label in the claim. A Champion hold may also carry the verified release
/// the run evaluated when a complete fingerprint is unavailable. Pure.
#[must_use]
pub fn release_inputs(
    claimed: Option<&Inputs>,
    outcome: &str,
    reason: Option<&str>,
    gate: Option<&str>,
) -> Option<Inputs> {
    use crate::step_dispatch::input_fingerprint::{release_carries_inputs, release_ci_requirement};
    let claimed = claimed?;
    let fp = &claimed.fingerprint;
    let sequencing_wait = claimed.kind.starts_with("champion_")
        && outcome.trim() == "ci_wait"
        && gate.map(str::trim) == Some("sequenced_hold");
    if release_carries_inputs(&claimed.kind, outcome, reason, gate)
        && fp.is_complete_for(&claimed.kind)
        && (!sequencing_wait || fp.sequenced)
        && release_ci_requirement(&claimed.kind, reason, gate).is_none_or(|ci| fp.ci == ci)
    {
        return Some(claimed.clone());
    }
    // An ordinary merge can write a fresh hold, and an external safeguard
    // can leave a re-evaluation with incomplete inputs. In either case
    // remember only the verified release this run already evaluated.
    if outcome == "noop" && reason == Some("held") && fp.verified_hold_release(&claimed.kind) {
        let mut seen = fp.hold_observation?;
        seen.inputs = None;
        return Some(Inputs {
            kind: claimed.kind.clone(),
            fingerprint: crate::step_dispatch::input_fingerprint::InputFingerprint {
                head: fp.head.clone(),
                released_hold: true,
                hold_observation: Some(seen),
                ..Default::default()
            },
        });
    }
    None
}

/// The items the captain ordered this host to park for the repo at `root`
/// (#13919), each once. The caller makes the park: a forge write that stays
/// the worker's (ADR-0027 §8).
pub fn take_park_orders(root: &Path) -> Vec<u32> {
    state().park_orders.remove(root).unwrap_or_default()
}

/// The park of `item` in the repo at `root` ended on this host (its
/// quarantine TTL ran out, or an operator cleared it), or the captain ordered
/// one and this host made none (#13919): tell the captain, so it stops
/// refusing claims for the item and forgets its fast-fail streak. `cause`
/// says which: only an operator's clear ([`ParkEndCause::Cleared`]) also lifts
/// the captain's no-progress hold (#14047). Sent without waiting. A no-op outside fleet mode; a call that gets no answer
/// leaves the captain's own bound on the hold
/// ([`super::table::FAST_FAIL_PARK_HOLD`]) to end it.
pub fn park_ended(root: &Path, item: u32, cause: ParkEndCause) {
    let Some(url) = host_endpoint(root) else {
        return;
    };
    let body = ParkEndedRequest {
        host_id: host_id(),
        repo: repo_of(root),
        item: u64::from(item),
        cause,
    };
    let facts = CallFacts {
        endpoint: proto::PARK_ENDED_PATH,
        repo: Some(body.repo.clone()),
        item: Some(body.item),
        ..CallFacts::default()
    };
    send_detached::<_, AckResponse>(&url, proto::PARK_ENDED_PATH, body, facts);
}

/// What the captain's record says about one item ([`held`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// A row stands for it: the host that row names (`None` for a held row,
    /// whose owner is outside fleet mode), the step, and the row's state.
    Row {
        host: Option<String>,
        step: String,
        state: HeldState,
        /// #18065: no lease comment backs the row.
        record_only: bool,
    },
    /// No row stands, and the captain was past its start-up grace window.
    Free,
    /// [`Free`](Self::Free), and the item's last record-only row ended this
    /// many seconds ago (#18065): what a released or expired lease record
    /// says of a claim that had one.
    Lapsed { ended_ago_s: u64 },
    /// No row stands, but the captain was still rebuilding its table after
    /// a start: a holder may simply not have heartbeated yet.
    Rebuilding,
}

impl Held {
    /// Whether the captain said outright that nobody holds the item.
    #[must_use]
    pub fn is_free(&self) -> bool {
        matches!(self, Self::Free | Self::Lapsed { .. })
    }
}

/// Ask the captain's record who holds `item` in the repo at `root` (#18047):
/// the first reader of the assignment table in place of a lease comment.
/// Blocks for at most about [`client::CALL_TIMEOUT`].
///
/// `Some` is the captain's answer, whatever it is; `None` means it could
/// not say: this host is not in fleet mode, it is in fallback (the captain
/// is not answering, so the heartbeat probes it and nothing else asks), the
/// call failed, or a captain from before the read answered `404`. A caller
/// falls back to the forge lease on `None` and on [`Held::Rebuilding`]. The
/// read feeds no hysteresis: a reconciler's question must not flip the
/// host's dispatch mode, and it renews nothing, so a reader cannot keep an
/// item held.
#[must_use]
pub fn held(root: &Path, item: u32) -> Option<Held> {
    let url = host_endpoint(root)?;
    if mode() == Mode::Fallback {
        return None;
    }
    let request = HeldRequest {
        host_id: host_id(),
        repo: repo_of(root),
        item: u64::from(item),
    };
    let started = Instant::now();
    let answer = client::read_held(&url, &request);
    let mut facts = CallFacts {
        endpoint: proto::HELD_PATH,
        latency: started.elapsed(),
        repo: Some(request.repo.clone()),
        item: Some(request.item),
        ..CallFacts::default()
    };
    let held = match &answer {
        Ok(r) => {
            facts.status = Some(200);
            facts.result = client::RESULT_OK;
            facts.server_epoch = Some(r.server_epoch.clone());
            if !r.held {
                facts.reason = Some("free".to_string());
                Some(match r.record_only_ended_s {
                    _ if r.grace => Held::Rebuilding,
                    Some(ended_ago_s) => Held::Lapsed { ended_ago_s },
                    None => Held::Free,
                })
            } else {
                facts.reason = Some("held".to_string());
                match (r.step.as_deref(), r.state) {
                    (Some(step), Some(state)) => {
                        facts.held_by.clone_from(&r.host);
                        facts.step = Some(step.to_string());
                        Some(Held::Row {
                            host: r.host.clone(),
                            step: step.to_string(),
                            state,
                            record_only: r.record_only,
                        })
                    }
                    // A held answer naming no step or state is malformed:
                    // read as no answer, like a grant with no id.
                    _ => None,
                }
            }
        }
        Err(e) => {
            facts.status = e.status();
            facts.result = client::RESULT_ERROR;
            facts.reason = Some(e.token().to_string());
            log::debug!(
                "fleet_dispatch: held read of {} #{item} got no answer ({e}); unknown",
                request.repo
            );
            None
        }
    };
    client::record(&facts);
    held
}

/// Whether the captain's record is another claimant's for a step `role` on
/// this host would release or claim: a row for another host, or for another
/// step of the item (#18065). `false` for this host's own row and for none.
#[must_use]
pub fn held_by_another(held: &Held, role: StepRole) -> bool {
    matches!(held, Held::Row { host, step, .. }
        if host.as_deref() != Some(host_id().as_str()) || step != role.as_str())
}

/// This host is being lost (#12876): release every assignment it holds with
/// `outcome`, so the captain's rows end now instead of at their TTL. Returns
/// how many releases were sent.
pub fn release_all(outcome: &str) -> usize {
    let grants: Vec<Grant> = {
        let mut s = state();
        s.prune_relaunch_holds(Instant::now());
        std::mem::take(&mut s.assignments)
            .into_values()
            .map(|a| a.grant)
            .chain(
                std::mem::take(&mut s.relaunch_holds)
                    .into_values()
                    .map(|(_, grant)| grant),
            )
            .collect()
    };
    for grant in &grants {
        send_release(grant, outcome, None, None, None, None);
    }
    grants.len()
}

/// The `POST /v1/release` body for the assignment `assignment_id` that ended
/// `outcome`: what [`release_with_relaunch`] worked out, as the wire carries
/// it. `gate` is the bounded gate a Champion stop named, sent beside the
/// outcome word so the captain can tell a stop the worker caused from one
/// the PR did (#17966); every release names this daemon's version, which the
/// captain keeps only on such a hold. Pure.
#[must_use]
pub fn release_body(
    assignment_id: &str,
    outcome: &str,
    gate: Option<&str>,
    inputs: Option<Inputs>,
    relaunch_in_s: Option<u64>,
) -> ReleaseRequest {
    let (fingerprint, kind) = inputs.map(|i| (i.fingerprint, i.kind)).unzip();
    ReleaseRequest {
        host_id: host_id(),
        assignment_id: assignment_id.to_string(),
        outcome: outcome.to_string(),
        fingerprint,
        kind,
        relaunch_in_s,
        gate: gate.map(str::to_string),
        daemon_version: Some(DAEMON_VERSION.to_string()),
    }
}

fn send_release(
    grant: &Grant,
    outcome: &str,
    gate: Option<&str>,
    inputs: Option<Inputs>,
    root: Option<PathBuf>,
    relaunch_in_s: Option<u64>,
) {
    let body = release_body(&grant.assignment_id, outcome, gate, inputs, relaunch_in_s);
    let facts = CallFacts {
        endpoint: proto::RELEASE_PATH,
        reason: Some(outcome.to_string()),
        repo: Some(grant.repo.clone()),
        item: Some(grant.item),
        step: Some(grant.step.clone()),
        assignment_id: Some(grant.assignment_id.clone()),
        ..CallFacts::default()
    };
    let item = u32::try_from(grant.item).ok();
    send_detached_then::<_, AckResponse>(
        &grant.url,
        proto::RELEASE_PATH,
        body,
        facts,
        move |ack| {
            if let (true, Some(root), Some(item)) = (ack.park, root, item) {
                state().park_orders.entry(root).or_default().push(item);
            }
        },
        |_| {},
    );
}

/// Cache the step tick's free slots and host role list for the heartbeat.
/// The work-request loop uses this same list. Local candidate admission still
/// checks the workspace's own load, disk, pool and claim gates.
pub fn note_capacity(free_slots: usize, roles_ok: &[String]) {
    state().capacity = Some((u32::try_from(free_slots).unwrap_or(u32::MAX), roles_ok.to_vec()));
}

/// The role names this host can run: every step role's, but `exhausted`.
#[must_use]
pub fn roles_ok(exhausted: &BTreeSet<String>) -> Vec<String> {
    // Several steps share a role name (the Champion's three): a set, so
    // each role is listed once, in a stable order.
    StepRole::ALL
        .iter()
        .map(|r| r.role_name().to_string())
        .filter(|name| !exhausted.contains(name))
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

/// Roles a normal local draw should skip while the captain asks us to wait.
/// Work requests and heartbeats still advertise the worker's actual capability.
pub(crate) fn local_role_holds(root: &Path, now: Instant) -> BTreeSet<&'static str> {
    let enabled = host_endpoint(root).is_some();
    let mut state = state();
    state.local_role_holds.retain(|_, until| *until > now);
    if enabled && state.hysteresis.mode() == Mode::Normal {
        state.local_role_holds.keys().copied().collect()
    } else {
        BTreeSet::new()
    }
}

/// One reaper tick of the registry at `root`, whose live steps are `live`
/// (`(sweep_id, item, role, started_at)`): record them, release any
/// assignment whose step is gone without an end, and send the host's
/// heartbeat when one is due. `started_at` rides the heartbeat as
/// [`LiveStep::started_at`] (#12873). A no-op while the flag is off and
/// nothing was ever granted.
pub fn on_reaper_tick(root: &Path, live: &[(String, u32, StepRole, DateTime<Utc>)]) {
    let url = host_endpoint(root);
    // #13942: the probe sidecar a heartbeat stores is a host-level fact, so
    // it resolves from the daemon workspace (`host_root`) the same way the
    // endpoint does, falling back to the ticking repo's root before one is
    // named. (#15091: the Codex holds are NOT — `account-health.json` is
    // per-workspace, so they fan out over the registered roots instead.)
    let probe_root = state()
        .host_root
        .clone()
        .unwrap_or_else(|| root.to_path_buf());
    let (vanished, heartbeat) = {
        let mut s = state();
        s.prune_relaunch_holds(Instant::now());
        if url.is_none() && s.assignments.is_empty() && s.live_by_root.is_empty() {
            return;
        }
        let ids: BTreeSet<&str> = live.iter().map(|(id, ..)| id.as_str()).collect();
        let gone: Vec<String> = s
            .assignments
            .iter()
            .filter(|(id, a)| a.root == root && !ids.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        let mut vanished: Vec<Grant> = gone
            .iter()
            .filter_map(|id| s.assignments.remove(id))
            .map(|a| a.grant)
            .collect();
        let repo = repo_of(root);
        let steps: Vec<(String, LiveStep)> = live
            .iter()
            .map(|(id, item, role, started_at)| {
                let assignment_id = s.assignments.get(id).map(|a| a.grant.assignment_id.clone());
                (
                    id.clone(),
                    LiveStep {
                        repo: repo.clone(),
                        item: u64::from(*item),
                        step: role.as_str().to_string(),
                        assignment_id,
                        started_at: Some(*started_at),
                        record_only: crate::pr_lease_reap::record_only_path(root, id).exists(),
                    },
                )
            })
            .collect();
        let now = Instant::now();
        s.live_by_root.insert(
            root.to_path_buf(),
            LiveSet {
                refreshed: now,
                steps,
            },
        );
        vanished.extend(prune_stale(&mut s, now));
        let due = s
            .last_heartbeat
            .is_none_or(|at| now.saturating_duration_since(at) >= HEARTBEAT_GAP);
        let heartbeat = match (&url, &s.capacity) {
            (Some(url), Some((free_slots, roles_ok))) if due => {
                let request = HeartbeatRequest {
                    host_id: host_id(),
                    live: s
                        .live_by_root
                        .values()
                        .flat_map(|set| &set.steps)
                        .map(|(_, step)| step.clone())
                        .collect(),
                    free_slots: *free_slots,
                    roles_ok: roles_ok.clone(),
                    codex_holds: None,
                    codex_releases: None,
                };
                s.last_heartbeat = Some(now);
                Some((url.clone(), request))
            }
            _ => None,
        };
        (vanished, heartbeat)
    };
    for grant in &vanished {
        send_release(grant, "failed", None, None, None, None);
    }
    if let Some((url, mut request)) = heartbeat {
        // Read registered workspaces outside the worker state mutex.
        let roots = crate::tokens_pool::health::codex_health_roots(&probe_root);
        let now = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
        request.codex_releases =
            crate::tokens_pool::health::live_codex_releases_across(&roots, now);
        request.codex_holds = crate::tokens_pool::health::reported_codex_holds(
            &roots,
            [],
            request.codex_releases.as_deref().unwrap_or_default(),
            now,
        );
        let facts = CallFacts {
            endpoint: proto::HEARTBEAT_PATH,
            ..CallFacts::default()
        };
        // #17558: the heartbeat is how a burst reaches an idle host. Its
        // answer says whether one is running; no answer says the captain
        // cannot confirm one.
        let burst_root = probe_root.clone();
        let failed_root = burst_root.clone();
        let (burst_url, failed_url) = (url.clone(), url.clone());
        send_detached_then::<_, HeartbeatResponse>(
            &url,
            proto::HEARTBEAT_PATH,
            request,
            facts,
            move |resp| {
                overlay::apply_answer(&burst_root, &burst_url, resp.burst.clone());
                if resp.token_probe.is_none()
                    && resp.codex_holds.is_none()
                    && resp.codex_releases.is_none()
                {
                    return;
                }
                // Workspace lock acquisition and file syncs can take seconds.
                // Keep the fleet client's single network thread available for RPCs.
                tokio::task::spawn_blocking(move || {
                    if let Some(snapshot) = &resp.token_probe {
                        // Overlapping answers must compare and replace the host's
                        // probe sidecar serially, so the freshest probe stays on disk.
                        static SIDECAR_WRITE: Mutex<()> = Mutex::new(());
                        let _guard = SIDECAR_WRITE
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let dir = crate::tokens_pool::paths::resolve_tokens_dir(&probe_root);
                        crate::tokens_pool::fleet_probe::apply_snapshot(&dir, snapshot, Utc::now());
                    }
                    if resp.codex_holds.is_some() || resp.codex_releases.is_some() {
                        let roots = crate::tokens_pool::health::codex_health_roots(&probe_root);
                        let now = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
                        let releases = resp.codex_releases.as_deref().unwrap_or_default();
                        // The merge reads accepted release evidence under the
                        // workspace lock, including evidence from earlier replies.
                        crate::tokens_pool::health::apply_codex_releases_across(
                            &roots,
                            releases,
                            crate::tokens_pool::health::FLEET_HOLD_PROVENANCE,
                            now,
                        );
                        if let Some(holds) = &resp.codex_holds {
                            crate::tokens_pool::health::merge_codex_holds_across(
                                &roots, holds, now,
                            );
                        }
                    }
                });
            },
            move |e| {
                log::debug!("fleet_dispatch: heartbeat got no answer ({e})");
                overlay::contact_failed_at(&failed_root, &failed_url);
            },
        );
    }
}

/// Drop every repo whose live set is older than [`live_stale_after`] at
/// `now`, and take out its grants, to be released `failed` (module docs).
/// A grant whose repo never recorded a live set ages out the same way from
/// when it was noted spawned. The repo ticking now was just refreshed, so it
/// is never dropped. Pure over `state`.
fn prune_stale(state: &mut State, now: Instant) -> Vec<Grant> {
    let stale_after = live_stale_after();
    let stale = |at: Instant| now.saturating_duration_since(at) > stale_after;
    let dropped: BTreeSet<PathBuf> = state
        .live_by_root
        .iter()
        .filter(|(_, set)| stale(set.refreshed))
        .map(|(root, _)| root.clone())
        .collect();
    for root in &dropped {
        state.live_by_root.remove(root);
        log::warn!(
            "fleet_dispatch: {} has not refreshed its live steps for over {}s. Dropping them from the heartbeat and releasing their grants",
            root.display(),
            stale_after.as_secs()
        );
    }
    let orphaned: Vec<String> = state
        .assignments
        .iter()
        .filter(|(_, a)| {
            dropped.contains(&a.root)
                || (!state.live_by_root.contains_key(&a.root) && stale(a.since))
        })
        .map(|(id, _)| id.clone())
        .collect();
    orphaned
        .iter()
        .filter_map(|id| state.assignments.remove(id))
        .map(|a| a.grant)
        .collect()
}

/// The slots this tick may fill, and whether it runs in fallback: the
/// reduced budget ([`fallback::draw_budget`]) when the flag is on for the
/// host ([`host_endpoint`]) and the host is in fallback, counted on `loom.fleet_dispatch.fallback_ticks`
/// with the reason fallback began. Unchanged when the flag is off.
#[must_use]
pub fn tick_budget(root: &Path, free_slots: usize, spawn_concurrency: usize) -> (usize, bool) {
    if host_endpoint(root).is_none() {
        return (free_slots, false);
    }
    let (mode, reason) = {
        let s = state();
        (s.hysteresis.mode(), s.entry_reason)
    };
    if mode == Mode::Fallback {
        use crate::telemetry::ops::{MetricName, MetricPoint};
        crate::observability::ops::emit_metrics(vec![MetricPoint::int(
            MetricName::FleetDispatchFallbackTicks,
            1,
        )
        .label("reason", reason)]);
    }
    (
        fallback::draw_budget(mode, free_slots, spawn_concurrency),
        mode == Mode::Fallback,
    )
}

/// One item the captain offered this host in answer to a `next` (#12817). A
/// candidate: it still passes the worker's gates, live pre-check and forge
/// pre-claim, and ends in [`refuse`] or [`release`] through its grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub grant: Grant,
    pub repo: String,
    pub item: u64,
    pub step: StepRole,
}

/// What one request for work came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextOutcome {
    /// Fleet dispatch is off for this host: nothing was sent.
    Off,
    /// This host is in fallback: the heartbeat probes, `next` waits.
    Fallback,
    /// The captain answered. `candidates` is empty when nothing fits, which
    /// is an answer and not a failure.
    Answered {
        candidates: Vec<Candidate>,
        /// The answer's `server_epoch` differs from the previous answer's:
        /// the captain restarted and its table was rebuilt.
        epoch_changed: bool,
        queue_age_s: Option<u64>,
    },
    /// No usable answer: counted toward fallback like any failed call.
    Failed,
}

/// Ask the captain for work for `free_slots` free slots (#12817). Blocks for
/// at most about [`client::CALL_TIMEOUT`]. An answer, empty or not, counts as
/// a success in the fallback hysteresis; a failure counts as one.
#[must_use]
pub fn request_next(root: &Path, free_slots: u32, roles_ok: &[String]) -> NextOutcome {
    let Some(url) = host_endpoint(root) else {
        return NextOutcome::Off;
    };
    if mode() == Mode::Fallback {
        return NextOutcome::Fallback;
    }
    let request = NextRequest {
        host_id: host_id(),
        free_slots,
        roles_ok: roles_ok.to_vec(),
        // #17576: this build starts a merge, a review or a fix without its
        // lease comment; the captain offers only those while the gate stands.
        defer_lease: Some(true),
        daemon_version: Some(DAEMON_VERSION.to_string()),
        record_only: record_only_enabled(root).then_some(true),
    };
    let started = Instant::now();
    let answer = client::post_blocking::<_, NextResponse>(&url, proto::NEXT_PATH, &request);
    let mut facts = CallFacts {
        endpoint: proto::NEXT_PATH,
        latency: started.elapsed(),
        ..CallFacts::default()
    };
    let outcome = match answer {
        Ok(resp) => {
            observe(true, None);
            // #17558: the answer says whether a burst is running.
            overlay::apply_answer(&dispatch_root(root), &url, resp.burst.clone());
            let candidates = candidates_of(&url, &resp);
            let epoch_changed = {
                let mut s = state();
                let changed = s
                    .next_epoch
                    .as_deref()
                    .is_some_and(|prev| prev != resp.server_epoch);
                s.next_epoch = Some(resp.server_epoch.clone());
                changed
            };
            if epoch_changed {
                log::info!(
                    "fleet_dispatch: the captain restarted (new epoch {}); work requests carry on",
                    resp.server_epoch
                );
            }
            facts.status = Some(200);
            facts.server_epoch = Some(resp.server_epoch.clone());
            if candidates.is_empty() {
                facts.result = client::RESULT_OK;
                facts.reason = Some("empty".to_string());
            } else {
                facts.result = client::RESULT_GRANTED;
            }
            NextOutcome::Answered {
                candidates,
                epoch_changed,
                queue_age_s: resp.queue_age_s,
            }
        }
        Err(e) => {
            observe(false, Some(&e));
            overlay::contact_failed_at(&dispatch_root(root), &url);
            facts.status = e.status();
            facts.result = client::RESULT_ERROR;
            facts.reason = Some(e.token().to_string());
            log::info!("fleet_dispatch: a work request got no answer ({e})");
            NextOutcome::Failed
        }
    };
    client::record(&facts);
    outcome
}

/// The usable assignments of `resp`. One whose step this build does not know
/// or that names no id or an item beyond `u32` is refused back to the captain
/// at once so its row does not sit out its TTL.
fn candidates_of(url: &str, resp: &NextResponse) -> Vec<Candidate> {
    let mut out = Vec::new();
    for a in &resp.assignments {
        let grant = Grant {
            assignment_id: a.assignment_id.clone(),
            url: url.to_string(),
            repo: a.repo.clone(),
            item: a.item,
            step: a.step.clone(),
            lineage: None,
            inputs: None,
            lease_deferred: a.lease_deferred,
            record_only: a.record_only,
        };
        match (a.step.parse::<StepRole>(), a.assignment_id.is_empty()) {
            (Ok(step), false) if u32::try_from(a.item).is_ok() => out.push(Candidate {
                repo: a.repo.clone(),
                item: a.item,
                step,
                grant,
            }),
            (_, true) => log::warn!("fleet_dispatch: dropped an assignment with no id"),
            _ => {
                log::warn!(
                    "fleet_dispatch: refusing an assignment this build cannot run ({} #{} {})",
                    a.repo,
                    a.item,
                    a.step
                );
                refuse(&grant, "unknown_step");
            }
        }
    }
    out
}

/// Keep the grants of `candidates` for the claims that follow: the step tick
/// draws them through its gates, and the spawn's [`claim`] takes the grant
/// instead of asking the captain again. Replaces an earlier offer of the same
/// item; one the tick leaves unclaimed is given back by [`decline_offered`].
pub fn offer(candidates: &[Candidate]) {
    let mut s = state();
    for c in candidates {
        s.offered
            .retain(|g| !same_item(g, &c.grant.repo, c.grant.item, &c.grant.step));
        s.offered.push(c.grant.clone());
    }
}

fn same_item(g: &Grant, repo: &str, item: u64, step: &str) -> bool {
    g.item == item && g.step == step && g.repo.eq_ignore_ascii_case(repo)
}

/// The offered grant for `(repo, item, step)`, removed.
fn take_offered(repo: &str, item: u64, step: &str) -> Option<Grant> {
    let mut s = state();
    let at = s
        .offered
        .iter()
        .position(|g| same_item(g, repo, item, step))?;
    Some(s.offered.remove(at))
}

/// Give back every offered grant no claim took (`reason` is the refusal
/// token): the item did not pass this host's gates, or the tick had no slot
/// for it, so its row must not sit out its TTL. Returns how many.
pub fn decline_offered(reason: &str) -> usize {
    let left = std::mem::take(&mut state().offered);
    for grant in &left {
        refuse(grant, reason);
    }
    left.len()
}

/// [`candidates_of`] for another module's tests.
#[cfg(test)]
pub(crate) fn candidates_for_test(url: &str, resp: &NextResponse) -> Vec<Candidate> {
    candidates_of(url, resp)
}

/// Forget every grant, live set and mode (tests).
#[cfg(test)]
pub(crate) fn reset_for_test() {
    *state() = State::default();
}

#[cfg(test)]
pub(crate) fn role_hold_deadline_for_test(role: StepRole) -> Option<Instant> {
    state().local_role_holds.get(role.role_name()).copied()
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
