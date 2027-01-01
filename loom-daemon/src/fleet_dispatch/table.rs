//! The captain's assignment table and its Phase 1 policy (#12449).
//!
//! Pure: no I/O, no clock reads, no randomness. Every call takes `now` from
//! the caller's **monotonic** clock ([`Mono`]), so expiry never depends on a
//! worker timestamp and tests drive time by hand.
//!
//! # Rows
//!
//! One row per `(repo, item)`, in one of four states:
//!
//! - [`RowState::Granted`]: the captain granted it; the worker has not yet
//!   listed it in a heartbeat.
//! - [`RowState::Live`]: a heartbeat lists it. A row is created `Live` for a
//!   step the captain never granted (a fallback or attended step), which is
//!   how the table is rebuilt after a restart.
//! - [`RowState::Held`]: a granted item lost the forge order (`refuse` with
//!   `claim_lost`). Someone outside fleet mode owns it; nobody is assigned it
//!   until the forge lease could have lapsed.
//!
//! Granted and live rows live [`Policy::assignment_ttl`] (forge lease TTL
//! plus a margin) from the grant or the last heartbeat that listed them; held
//! rows live [`Policy::hold_ttl`] (the forge lease TTL). A row a host stops
//! listing without a `release` or `refuse` is **not** dropped early: it ends
//! with its TTL, so the captain never re-assigns an item before a forge lease
//! posted for it could have lapsed.
//!
//! A [`RATE_LIMITED_OUTCOME`] release that carries a `relaunch_in_s` (#16601)
//! reserves the row for its host ([`RowState::Relaunch`]). After the key
//! cooldown the host has a bounded window to reclaim the same assignment in
//! the worktree it edited. Other hosts wait until the reservation ends.
//!
//! # Policy
//!
//! A claim is refused, in this order:
//!
//! 1. `grace` during the start-up window: [`Policy::grace`] after start, or
//!    until every expected host (the roster hosts whose fleet config turns
//!    fleet mode on, [`Table::set_expected`]) has heartbeated, whichever is
//!    first;
//! 2. `held` when another host's row (or a held row) holds the
//!    `(repo, item)`, or when any other row holds the repo's
//!    `champion_merge` step, or while a no-progress hold is in force on the
//!    `(repo, item, step)` (below);
//! 3. `not_eligible` when the step's role is not in the host's last reported
//!    `roles_ok` (Phase 1 decides eligibility by `roles_ok` only; a step name
//!    this build does not know has no role, so it is `not_eligible` too).
//!
//! The captain applies **no capacity limit** (#12864). Its rows for a host
//! live until the worker releases them or their TTL ends, so a count of them
//! runs above what the host is actually running; refusing on that count
//! (the former `cap` refusal) stalled hosts that had free slots. Capacity is
//! the worker's own: it claims only for the free slots its tick computed
//! (`maxConcurrent` less what it already runs), and a full worker does not ask.
//! [`RefusalReason::Cap`] stays in the wire enum for mixed-version fleets,
//! but this table never emits it.
//!
//! # The no-progress cooldown (#12541)
//!
//! A step that ends without moving its item (a `release` whose outcome is
//! not progress, [`release_progressed`]) leaves a fleet-wide hold on its
//! `(repo, item, step)`: every host's next claim for it is refused `held`
//! until the hold ends, so no host redraws an item another host just found
//! nothing to do on. Each host's own outcome ledger cools the pair down too,
//! but only locally; before this the next host drew it the moment the
//! assignment was released, every ~90 s across the fleet. The hold escalates
//! per consecutive no-progress release of the same triple
//! ([`Policy::no_progress`]: 30 min, 2 h, 6 h, then 24 h), and a progressing
//! release of **any** step on the item clears every hold on it (the item
//! changed state, so the next step is a new question). The streak is
//! forgotten once a hold has been over for the ladder's last rung.
//!
//! Soft, like every row: a captain restart forgets the holds, and the hosts'
//! local ledgers are the only brake until the next no-progress release.
//!
//! # A hold the worker caused (#17966)
//!
//! A no-progress release whose stop gate names the worker, not the PR
//! ([`WORKER_CAUSED_GATES`]: a read that failed, a pin or guard the host
//! lacked, a session placed where its step cannot complete) says nothing
//! about the item. It keeps the streak as it was, using the first rung for
//! a skip and the flat CI-wait duration for a requeue. The hold records the
//! gate and releasing daemon version. A grant to a **newer** daemon ends the
//! hold immediately and keeps the streak. An ordinary hold records neither,
//! so no version lifts it; and a release or a claim that names no version
//! keeps the time-only rule.
//!
//! # Inputs, not just time (#16722)
//!
//! A no-progress ([`INPUT_HOLD_OUTCOMES`]), [`CHAMPION_HELD`] or `ci_wait` release may carry
//! the step's [`Inputs`]: its kind (the step wire name, since several kinds
//! share one launch role; only an [`input_fingerprint::is_scoped`] kind is
//! accepted) and an [`InputFingerprint`] of what the step evaluated.
//! The hold stores them. A failure (`failed`, `fast_fail`) or any other
//! outcome stores none, so a crash never parks an item until something
//! changes. A claim that carries inputs of the same kind is then compared
//! with them ([`InputFingerprint::compare`]):
//!
//! - **equal**: refused [`RefusalReason::Unchanged`] while the hold stands.
//!   Issue rechecks keep their existing deadlines (#12513, #18137).
//!   Once a PR hold has ended it is re-armed
//!   at the next rung of the ladder, so unchanged draws back off
//!   exponentially. The backoff is bounded: once a hold at the ladder's
//!   last rung ends, the claim is decided by time alone and granted, so a
//!   PR whose inputs never change still gets one run per last rung (24 h),
//!   the cadence the time-only ladder already had there. An input the
//!   fingerprint cannot see (a formal review, say) therefore delays a run by
//!   at most the ladder, never forever. A `ci_wait` hold never climbs: it is re-armed at
//!   the flat [`Policy::ci_wait`] with its streak kept, because CI changes the
//!   inputs on its own schedule and a refused host re-checks only when its
//!   refusal's retry ends, so the next step is still drawn within minutes of
//!   CI concluding. It is bounded as well: once [`CI_WAIT_INPUT_CAP`] (2 h)
//!   has passed since the release armed it, an ended `ci_wait` hold is
//!   decided by time alone and granted, because some waits end on time and
//!   not on an input (a head whose CI never starts keeps the same summary
//!   forever, and the Judge re-triggers or parks it only past two hours).
//!   No hold kind holds an item forever.
//! - **changed**: the triple's hold and streak are dropped and the claim
//!   goes on, even before the hold's time is up.
//! - **incomparable** (missing inputs or different kinds): use the timer.
//!   One transition is a release in its own right: a held Champion PR becomes
//!   an ordinary merge with changed labels and complete observations.
//!   Champion can also report which hold release it evaluated, independently
//!   of CI. New release evidence lifts that hold. Repeating the evidence
//!   with an incomplete fingerprint leaves the retry on its timer.
//!   The evidence is the release's head-bound value, and for an ordinary
//!   merge the trusted thread around the release (#17697): a second release
//!   at the same head differs from the first by a new hold notice or a new
//!   trusted comment, never by Champion's own acknowledgement of the
//!   release, and a thread one side did not read differs in nothing.
//!
//! Which inputs count is the kind's own ([`InputFingerprint::compare`]).
//! The base SHA counts for the ordinary merge and the Doctor and not for a
//! hold re-evaluation (#17692, [`input_fingerprint::BASE_KINDS`]): a merge
//! to the base branch is not a release of a Champion hold, so it neither
//! compares as changed nor reads as new release evidence (that evidence
//! carries a hash of the same inputs), and a held PR's hold and streak stand
//! whichever base tip each host names. A worker from before that change
//! names a base and sends its hash under another name; both are ignored
//! here. A captain from before it reads a claim that names no base as
//! incomplete and decides it by time.
//!
//! The check runs on a same-step re-grant too, so an item the captain
//! offered through `next` (which carries no inputs) is still refused when
//! the worker's own claim of it shows nothing changed. A release with no
//! inputs leaves its hold time-only; an environment release (host lost,
//! seat or provider refusal, sandbox or broker unavailable) stores nothing.
//!
//! # Attempt lineage (#12875)
//!
//! The table remembers, per `(repo, item, step)`, how many assignments have
//! ended, the last one's id and how it ended (`released` by its worker, or
//! `expired` with its TTL). The next grant of that triple carries them as a
//! [`Lineage`], so the worker's `loom.dispatch.step` span can be joined to
//! the attempt it replaces. A renewal is not a new attempt. The record is
//! bounded ([`LINEAGE_MAX`], and dropped after [`LINEAGE_MAX_AGE`]) and soft:
//! a captain restart forgets it and `attempt` starts again at one.
//!
//! # A claim on an item the host already holds
//!
//! Only a duplicate claim for the **same** `(item, step)` (spec §5.3) is an
//! idempotent re-grant: the same assignment id, the row renewed, no policy
//! check (the row already passed it). A claim for a **different** step on an
//! item the host holds is a new assignment: it runs the whole policy path
//! above (the one-`champion_merge`-per-repo lock, `roles_ok` and the cap,
//! counting the replaced row out of the cap), and only when granted replaces
//! the old row under a fresh assignment id. A refusal leaves the old row as
//! it was. The step on a row is never rewritten by a claim, so a host whose
//! `release` was lost cannot turn a stale `judge` row into a `champion_merge`
//! grant that skipped both the merge lock and its own `roles_ok`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::proto::{
    HeartbeatRequest, InputFingerprint, LiveStep, ParkEndCause, RefusalReason, REFUSE_CLAIM_LOST,
};
use crate::install_compat::Version;
use crate::step_dispatch::input_fingerprint::{self, Comparison};
use crate::step_role::StepRole;

/// A reading of the server's monotonic clock: time since an arbitrary fixed
/// origin (the server's start).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Mono(pub Duration);

impl Mono {
    /// `self + d`.
    #[must_use]
    pub fn plus(self, d: Duration) -> Mono {
        Mono(self.0.saturating_add(d))
    }

    /// Whole seconds from `self` until `later`, at least `min`.
    #[must_use]
    pub fn secs_until(self, later: Mono, min: u64) -> u64 {
        later.0.saturating_sub(self.0).as_secs().max(min)
    }
}

/// The forge lease TTL's default (`LOOM_LEASE_TTL_MINUTES`, 15 min); the
/// server resolves the live value with
/// [`crate::claim_reconciliation::resolve_lease_ttl_minutes`].
pub const FORGE_LEASE_TTL: Duration = Duration::from_secs(15 * 60);
/// The margin a captain row outlives the forge lease by.
pub const ASSIGNMENT_TTL_MARGIN: Duration = Duration::from_secs(5 * 60);
/// The default start-up grace window.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(90);
/// The default soft host-affinity window after a progressing release (#18123).
pub const DEFAULT_SOFT_AFFINITY: Duration = Duration::from_secs(90);

/// The most `(repo, item, step)` lineage records kept; the oldest end goes
/// first (#12875).
pub const LINEAGE_MAX: usize = 4096;
/// How long a lineage record outlives the end it records (#12875): the
/// no-progress ladder's last rung, so a retry after a long hold still joins.
pub const LINEAGE_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// How long an ended assignment id is remembered (#13009): well past the
/// assignment TTL, which bounds how stale a heartbeat can be.
const ENDED_ID_MAX_AGE: Duration = Duration::from_secs(3600);
/// The most expired assignments buffered for the server to report between
/// two drains (#12875).
const EXPIRED_BUFFER_MAX: usize = 1024;
/// The longest a `rate_limited` release may keep an item for its host's
/// relaunch (#16601): the step ledger's own ceiling on a window, so the
/// worker's figure cannot hold the item for longer than the host's ledger
/// would wait.
pub const RELAUNCH_HOLD_MAX_SECS: u64 = 24 * 3600;

/// Time for the owning worker to draw again after the key becomes available.
const RELAUNCH_PICKUP_SECS: u64 = 5 * 60;

/// Total reservation lifetime on the captain and on the releasing worker.
pub(super) fn relaunch_hold_duration(wait_secs: u64) -> Duration {
    Duration::from_secs(
        wait_secs
            .saturating_add(RELAUNCH_PICKUP_SECS)
            .min(RELAUNCH_HOLD_MAX_SECS),
    )
}

/// `retry_after_s` of a `held` refusal, at most.
const HELD_RETRY_MAX_SECS: u64 = 60;
/// `retry_after_s` of a `not_eligible` refusal.
const NOT_ELIGIBLE_RETRY_SECS: u64 = 60;

/// The default no-progress cooldown ladder (#12541): the hold after the
/// first, second, third and every later consecutive no-progress release of
/// one `(repo, item, step)`.
pub const DEFAULT_NO_PROGRESS_LADDER: [Duration; 4] = [
    Duration::from_secs(30 * 60),
    Duration::from_secs(2 * 3600),
    Duration::from_secs(6 * 3600),
    Duration::from_secs(24 * 3600),
];

/// The `release` outcomes that moved the item: the step's `verdict` class
/// (`proto::ReleaseRequest`), and the plain words a later client may send
/// for the same thing. Everything else, including an unknown token, holds.
pub const PROGRESS_OUTCOMES: [&str; 4] = ["verdict", "merged", "moved", "success"];

/// The `release` outcome of a step that ended waiting on CI (Judge
/// `ci_pending`) or on a retry (Champion `requeued`, any gate, #12551): neither
/// progress nor a failure to find work. It arms [`Policy::ci_wait`], not the escalating
/// ladder, and leaves the streak and the item's other holds alone.
pub const CI_WAIT_OUTCOME: &str = "ci_wait";

/// Champion placed or kept a hold. Only this outcome lets a new verified
/// release lift the cooldown when either fingerprint is incomplete.
pub const CHAMPION_HELD: &str = "champion_held";

/// The `release` outcome of a step whose host was lost to an EC2 spot
/// reclaim or rebalance (#12876). Not progress, but not the item's fault
/// either: the row ends and nothing is held, so the next draw may take it.
pub const HOST_LOST_OUTCOME: &str = "host_lost";

/// The `release` outcome of a Builder step that failed fast for a reason that
/// is the item's own (#13919): inside the fast-fail window, not an
/// environmental class. A non-progress outcome like any other (it climbs the
/// no-progress ladder), and in addition counted per `(repo, item)` across hosts
/// toward the fast-fail park ([`FAST_FAIL_PARK_THRESHOLD`]).
pub const FAST_FAIL_OUTCOME: &str = "fast_fail";

/// Consecutive attributable fast-failure releases of one item, across hosts,
/// at which the captain orders the park (the #11854 threshold).
pub const FAST_FAIL_PARK_THRESHOLD: u32 = 3;

/// How long a fast-fail streak that has not ordered a park stands without a
/// new attributable release (`MAX_PEER_FAST_FAIL_STREAK_AGE`, 24 h).
pub const FAST_FAIL_STREAK_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// The longest a park order refuses claims for its item: the default
/// quarantine TTL, counted from the order. The hold stands for the park, not
/// for the streak: a worker whose park ends sooner (TTL expiry, an operator's
/// `quarantine clear`), or that made no park, says so
/// ([`Table::end_fast_fail_park`]) and the hold ends then. This bound is the
/// backstop for a park-ended call that never arrives, and a park that outlasts
/// it (an escalated TTL) keeps the item ineligible on the forge. When it
/// lapses the streak is forgotten with it, so the count starts again.
pub const FAST_FAIL_PARK_HOLD: Duration =
    Duration::from_secs(crate::sweep_registry::DEFAULT_QUARANTINE_TTL_SECS);

/// The `release` outcome of a step that died because its api-key seat was
/// exhausted (the provider refused the launch; #13966). Not progress, but
/// not the item's fault either: the seat is marked to its reset and the
/// draw falls through to the next runtime, so the row ends and nothing is
/// held — the next draw may take the item at once.
pub const PROVIDER_EXHAUSTED_OUTCOME: &str = "provider_exhausted";

/// The `release` outcome of a step that ended on its provider's rate limit
/// (#16599): the harness retried the refusal and never recovered. As with
/// [`PROVIDER_EXHAUSTED_OUTCOME`], not the item's fault — the seat is marked
/// for the limit's short cooldown and the draw falls through — so the row
/// ends, nothing is held, and the item's failure history is left as it was.
/// A release that also carries `relaunch_in_s` (#16601) keeps the row for
/// the host instead, until the refused key is selectable again, so the
/// relaunch runs there ([`Table::release_for_relaunch`]).
pub const RATE_LIMITED_OUTCOME: &str = "rate_limited";

/// The `release` outcome of a step whose runtime sandbox refused every tool
/// call (`SANDBOX_UNAVAILABLE`, #14455): the session ran nothing. Not
/// progress, but not the item's fault either — the seat's sandbox is broken,
/// and the seat is held for its own repair — so, like
/// [`PROVIDER_EXHAUSTED_OUTCOME`], the row ends and nothing is held: no
/// no-progress rung, and the item's fleet-wide fast-fail streak is left as it
/// was (#14506).
pub const SANDBOX_UNAVAILABLE_OUTCOME: &str = "sandbox_unavailable";

/// The `release` outcome of a Champion merge step whose session could not
/// resolve or probe the status broker its target requires (#16588): the
/// step was placed where the handoff cannot complete. Not progress, but not
/// the item's fault either — the next attempt belongs on a host-checkout
/// session — so, like [`SANDBOX_UNAVAILABLE_OUTCOME`], the row ends and
/// nothing is held: no no-progress rung, and the fast-fail streak is left as
/// it was.
pub const BROKER_UNAVAILABLE_OUTCOME: &str =
    crate::step_dispatch::outcome_ledger::BROKER_UNAVAILABLE;

/// The `release` outcome of a Champion merge step that met a protected merge
/// in a private seat (#16710): the next attempt belongs on a host checkout.
/// Ends the row and holds nothing, like [`BROKER_UNAVAILABLE_OUTCOME`].
pub const HOST_CHECKOUT_REQUIRED_OUTCOME: &str =
    crate::step_dispatch::outcome_ledger::HOST_CHECKOUT_REQUIRED;

/// The no-progress `release` outcomes whose [`Inputs`] a hold stores
/// (#16722): a run that ended cleanly without moving the item. A failure
/// (`failed`, [`FAST_FAIL_OUTCOME`]) or an unknown token keeps its hold
/// time-only, so equal inputs never stretch a hold the item did not earn.
/// [`CI_WAIT_OUTCOME`] stores them on its own flat hold.
pub const INPUT_HOLD_OUTCOMES: [&str; 2] = ["noop", "refused"];

/// The Champion stop gates whose cause was the worker, not the PR (#17966):
/// a read the host could not complete (`facts_unread`), a pin or a guard the
/// host lacked (`pin_missing`, `guard_refused`), or a session placed where
/// its step cannot complete (`broker_unavailable`, `host_checkout_required`).
pub const WORKER_CAUSED_GATES: [&str; 5] = [
    "facts_unread",
    "broker_unavailable",
    "pin_missing",
    "guard_refused",
    "host_checkout_required",
];

/// Whether the bounded Champion gate names a worker-side stop.
#[must_use]
pub fn worker_caused_gate(gate: &str) -> bool {
    WORKER_CAUSED_GATES.contains(&gate.trim())
}

/// Default [`Policy::ci_wait`]: long enough that the fleet does not redraw
/// the item every ~90 s while CI runs, short enough that its next step is
/// drawn within minutes of CI finishing.
pub const DEFAULT_CI_WAIT: Duration = Duration::from_secs(5 * 60);

/// How long unchanged inputs may keep re-arming one `ci_wait` hold (#16722,
/// module docs) before the claim is decided by time alone and granted. Some
/// CI waits end on time, not on an input: a head whose runs never start
/// (every Actions run `startup_failure`, a required context that never
/// registers) keeps the same check summary forever, and the Judge only
/// re-triggers or parks such a head once it is older than two hours
/// (`judge.md` §"Pending is not always running"). Two hours matches that
/// bound, so the Judge is drawn again once the head can have crossed it.
pub const CI_WAIT_INPUT_CAP: Duration = Duration::from_secs(2 * 60 * 60);

/// Whether a `release` with `outcome` moved its item (no cooldown).
/// Conservative: only a clear success skips the hold.
#[must_use]
pub fn release_progressed(outcome: &str) -> bool {
    PROGRESS_OUTCOMES.contains(&outcome.trim())
}

/// The table's timing knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// Lifetime of a granted or live row without renewal.
    pub assignment_ttl: Duration,
    /// Lifetime of a held (`claim_lost`) row.
    pub hold_ttl: Duration,
    /// The start-up grace window's upper bound.
    pub grace: Duration,
    /// The no-progress cooldown ladder (module docs): rung `n` is the hold
    /// after the `n+1`th consecutive no-progress release, the last rung
    /// repeating. A zero rung arms no hold.
    pub no_progress: [Duration; 4],
    /// The flat hold after a [`CI_WAIT_OUTCOME`] release (#12551) or a
    /// `ci_pending` refuse (#15981).
    pub ci_wait: Duration,
    /// Soft host-affinity window after a progressing release (#18123): while
    /// the releasing host has a fresh heartbeat, admits the requested role in
    /// `roles_ok`, and reports `free_slots > 0`, peers wait up to this long
    /// so the host with the warm session and worktree gets first shot at the
    /// follow-up step. Zero disables soft affinity.
    pub soft_affinity: Duration,
}

impl Policy {
    /// This policy with the no-progress ladder `ladder`.
    #[must_use]
    pub fn with_no_progress(mut self, ladder: [Duration; 4]) -> Self {
        self.no_progress = ladder;
        self
    }

    /// This policy with the soft host-affinity window `soft_affinity`.
    #[must_use]
    pub fn with_soft_affinity(mut self, soft_affinity: Duration) -> Self {
        self.soft_affinity = soft_affinity;
        self
    }

    /// The hold after the `streak`th (1-based) consecutive no-progress
    /// release.
    #[must_use]
    pub fn no_progress_hold(&self, streak: u32) -> Duration {
        let i = usize::try_from(streak.saturating_sub(1)).unwrap_or(usize::MAX);
        self.no_progress[i.min(self.no_progress.len() - 1)]
    }
}

impl Policy {
    /// The policy for a forge lease TTL of `lease_ttl_minutes`: rows live the
    /// lease TTL plus [`ASSIGNMENT_TTL_MARGIN`], holds the lease TTL. A
    /// non-finite or non-positive value takes the default lease TTL.
    #[must_use]
    pub fn for_lease_ttl_minutes(lease_ttl_minutes: f64, grace: Duration) -> Self {
        let lease = if lease_ttl_minutes.is_finite() && lease_ttl_minutes > 0.0 {
            Duration::from_secs_f64((lease_ttl_minutes * 60.0).min(7.0 * 86_400.0))
        } else {
            FORGE_LEASE_TTL
        };
        Self {
            assignment_ttl: lease + ASSIGNMENT_TTL_MARGIN,
            hold_ttl: lease,
            grace,
            no_progress: DEFAULT_NO_PROGRESS_LADDER,
            ci_wait: DEFAULT_CI_WAIT,
            soft_affinity: DEFAULT_SOFT_AFFINITY,
        }
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            assignment_ttl: FORGE_LEASE_TTL + ASSIGNMENT_TTL_MARGIN,
            hold_ttl: FORGE_LEASE_TTL,
            grace: DEFAULT_GRACE,
            no_progress: DEFAULT_NO_PROGRESS_LADDER,
            ci_wait: DEFAULT_CI_WAIT,
            soft_affinity: DEFAULT_SOFT_AFFINITY,
        }
    }
}

/// A row's state. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Granted,
    Live,
    Held,
    /// Released by its host for a retry once the refused key is available.
    Relaunch {
        ready_at: Mono,
    },
}

/// One `(repo, item)` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The host running or granted it; `None` for a held row (the owner is
    /// outside fleet mode).
    pub host: Option<String>,
    pub step: String,
    pub assignment_id: String,
    pub state: RowState,
    /// Whether the captain granted it (as opposed to learning it from a live
    /// set). A `claim_lost` on a granted row is the split-brain measure.
    pub granted: bool,
    pub deadline: Mono,
}

impl Row {
    fn reserve_relaunch(&mut self, now: Mono, wait: u64) {
        self.state = RowState::Relaunch {
            ready_at: now.plus(Duration::from_secs(wait.min(RELAUNCH_HOLD_MAX_SECS))),
        };
        self.deadline = now.plus(relaunch_hold_duration(wait));
    }
}

/// The record's answer for one item ([`Table::held`], #18047).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The row that stands for the item, if any.
    pub row: Option<Row>,
    /// The captain is still in its start-up grace window: a [`None`] row
    /// may only mean a holder has not heartbeated yet.
    pub grace: bool,
}

/// What the table last heard from a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostState {
    pub free_slots: u32,
    /// How many steps the last heartbeat listed.
    pub live_reported: u32,
    pub roles_ok: BTreeSet<String>,
    pub last_seen: Mono,
    /// The earliest `started_at` among the steps the last heartbeat listed:
    /// a worker-supplied wall-clock fact, stored as sent (#12873). `None`
    /// when the heartbeat listed no step, or none with a start (an older
    /// worker).
    pub oldest_live_started_at: Option<DateTime<Utc>>,
}

/// How recent a host's last heartbeat must be for its reported facts to be
/// exported as gauges (#12873): four missed 30 s heartbeats.
pub const HEARTBEAT_FRESH: Duration = Duration::from_secs(120);

/// What a host's last fresh heartbeat reported (#12873).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reported {
    pub free_slots: u32,
    pub live_reported: u32,
    pub oldest_live_started_at: Option<DateTime<Utc>>,
}

/// One host's gauges (#12873): its row counts, and what it reported when its
/// last heartbeat is fresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostGauges {
    pub granted: u32,
    pub live: u32,
    /// `None` for a host that never heartbeated, or whose last heartbeat is
    /// older than the freshness bound: no reported point, never a `0`.
    pub reported: Option<Reported>,
}

/// The table's gauge snapshot (#12873).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableGauges {
    /// Every host with a row or a fresh heartbeat.
    pub hosts: BTreeMap<String, HostGauges>,
    /// Held rows, fleet-wide (a held row has no host).
    pub held: u32,
}

/// A claim's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimDecision {
    Granted {
        assignment_id: String,
        ttl_s: u64,
        /// `true` when this re-granted the host's own existing grant.
        renewed: bool,
        /// The assignment this grant replaces, when the triple has one
        /// (#12875). Never set on a renewal.
        lineage: Option<Lineage>,
    },
    Refused {
        reason: RefusalReason,
        held_by: Option<String>,
        /// The holder's assignment id, on a `held` refusal from a live row
        /// (#12740). Telemetry only: never on the wire.
        holder_assignment_id: Option<String>,
        retry_after_s: u64,
    },
}

/// What a `refuse` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefuseOutcome {
    /// `claim_lost`: the row is now held for the forge lease TTL. `granted`
    /// says whether the captain had granted it.
    Held { granted: bool },
    /// A stale reason, or `ci_pending` (which also arms the `ci_wait`
    /// hold): the row is gone.
    Dropped,
    /// The host will retry this step in its own worktree.
    Reserved,
    /// No such assignment for this host.
    Unknown,
}

/// Rows removed by an expiry pass, by kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Expired {
    /// Granted or live rows that hit their TTL.
    pub assignments: u32,
    /// Holds that ended, including unclaimed relaunch reservations.
    pub holds: u32,
}

impl Expired {
    /// Whether anything expired.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.assignments == 0 && self.holds == 0
    }
}

/// How an assignment ended (#12875).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrevEnd {
    /// The worker released it, or gave it back with a `refuse`.
    Released,
    /// Its TTL ended with no release.
    Expired,
    /// The host was lost (a spot interruption): the worker released it with
    /// [`HOST_LOST_OUTCOME`] (#12876).
    HostLost,
}

impl PrevEnd {
    /// The `loom.dispatch.prev_end` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Released => "released",
            Self::Expired => "expired",
            Self::HostLost => "host_lost",
        }
    }
}

/// What a grant replaces: set on every grant after the first of its
/// `(repo, item, step)` (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lineage {
    /// Assignments of the triple that ended before this grant.
    pub attempt: u32,
    pub prev_assignment_id: String,
    pub prev_end: PrevEnd,
}

/// The last end recorded for one `(repo, item, step)`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LineageRecord {
    ended: u32,
    prev_assignment_id: String,
    prev_end: PrevEnd,
    at: Mono,
}

/// An assignment row that expired (#12875): what the captain reports as
/// `cause=lease_expired`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredAssignment {
    pub host: Option<String>,
    pub repo: String,
    pub item: u64,
    pub step: String,
    pub assignment_id: String,
    /// The repo's `champion_merge` holder once this row was gone, for a
    /// `champion_merge` row (#13009).
    pub merge_slot_holder: Option<String>,
}

/// A no-progress hold on one `(repo, item, step)` (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cooldown {
    /// Claims for the triple are refused `held` until then.
    pub until: Mono,
    /// Consecutive no-progress releases of the triple.
    pub streak: u32,
    /// The outcome of the release that set the hold (#12707).
    pub set_by_outcome: String,
    /// The assignment whose release set the hold (#12707).
    pub set_by_assignment_id: String,
    /// What that release saw (#16722); `None` keeps the hold time-only.
    pub inputs: Option<Inputs>,
    /// When this hold was armed by a release (#16722). Re-arming it on
    /// unchanged inputs keeps the stamp, so it bounds how long equal inputs
    /// can keep a `ci_wait` hold standing ([`CI_WAIT_INPUT_CAP`]).
    pub armed_at: Mono,
    /// The worker-caused gate that armed this hold (#17966, module docs);
    /// `None` for a hold the item earned, which no daemon version lifts.
    pub worker_gate: Option<String>,
    /// The daemon version of the release that armed a `worker_gate` hold,
    /// when it named one: a claim from a newer daemon ends that hold. `None`
    /// on every other hold, and for a release whose version does not parse.
    pub daemon_version: Option<Version>,
}

impl Cooldown {
    fn superseded_by(&self, version: Option<Version>) -> bool {
        version
            .zip(self.daemon_version)
            .is_some_and(|(asking, releasing)| asking > releasing)
    }
}

/// A step's kind and the inputs it saw (#16722, module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inputs {
    /// The step wire name (e.g. `champion_hold_reevaluate`).
    pub kind: String,
    pub fingerprint: InputFingerprint,
}

impl Inputs {
    /// A worker with only the legacy release flag can lift the first hold.
    /// Later holds need the identity of the evidence the new claim saw.
    fn releases_hold(&self, previous: Option<&Self>) -> bool {
        self.fingerprint.verified_hold_release(&self.kind)
            && match self.fingerprint.hold_observation {
                Some(seen) => {
                    seen.changed_since(previous.and_then(|i| i.fingerprint.hold_observation))
                }
                None => previous.is_none(),
            }
    }

    fn compare_claim(&self, claimed: &Self, role: &str) -> Comparison {
        // A Curator unpark can change the step without changing the role.
        if self.kind == claimed.kind
            || (role == "champion_promote"
                && input_fingerprint::issue_kind(&self.kind)
                && input_fingerprint::issue_kind(&claimed.kind))
        {
            return self.fingerprint.compare(&claimed.fingerprint, &self.kind);
        }
        // Removing the hold label changes the classifier's kind while the
        // two steps still share the same launch role and captain cooldown.
        if role == "champion_merge"
            && self.kind == "champion_hold_reevaluate"
            && claimed.kind == "champion_merge"
            && claimed.fingerprint.released_hold
            && self.fingerprint.is_complete_for(&self.kind)
            && claimed.fingerprint.is_complete_for(&claimed.kind)
            && self.fingerprint.labels != claimed.fingerprint.labels
        {
            return Comparison::Changed;
        }
        Comparison::Incomparable
    }

    /// Both halves of a request's optional pair, or `None`. The kind is a
    /// worker-supplied token that the hold stores and the captain later
    /// emits as `loom.fleet_dispatch.hold_kind`, so only a scoped kind
    /// ([`input_fingerprint::is_scoped`]) is kept: any other is always
    /// incomparable, and storing it would put an unbounded value on a span.
    #[must_use]
    pub fn from_wire(kind: Option<&str>, fingerprint: Option<&InputFingerprint>) -> Option<Self> {
        let kind = kind
            .map(str::trim)
            .filter(|k| input_fingerprint::is_scoped(k));
        match (kind, fingerprint) {
            (Some(kind), Some(fingerprint)) => Some(Self {
                kind: kind.to_string(),
                fingerprint: fingerprint.clone(),
            }),
            _ => None,
        }
    }
}

/// What a claim's inputs said about the triple's stored hold (#16722).
enum InputCheck {
    /// Equal inputs: refuse with this (possibly re-armed) hold.
    Unchanged(Box<Cooldown>),
    /// The inputs changed: the hold and streak are gone.
    Changed,
    /// Nothing to compare: decide by time.
    Unknown,
}

/// One item's fleet-wide fast-fail streak (#13919).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FastFailTally {
    /// Consecutive attributable fast-failure releases, across hosts.
    count: u32,
    /// When the latest one arrived.
    last: Mono,
    /// When the park was ordered (to the releasing worker of the threshold
    /// release); no second order is made while this stands.
    ordered: Option<Mono>,
}

impl FastFailTally {
    /// Still counted at `now`: an ordered park for [`FAST_FAIL_PARK_HOLD`]
    /// from the order, a streak without one for
    /// [`FAST_FAIL_STREAK_MAX_AGE`] from its latest release.
    fn stands(&self, now: Mono) -> bool {
        match self.ordered {
            Some(at) => at.plus(FAST_FAIL_PARK_HOLD) > now,
            None => self.last.plus(FAST_FAIL_STREAK_MAX_AGE) > now,
        }
    }
}

/// What a `release` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Released {
    /// The row was this host's and is now gone.
    pub known: bool,
    /// This release crossed the fast-fail threshold: the releasing worker is
    /// to park the item. Set on exactly one release per streak.
    pub park: bool,
}

/// A soft preference for the host whose progressing release moved an item
/// (#18123): gives that host first shot at the follow-up step while it is
/// fresh, eligible and has free capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SoftAffinity {
    preferred_host: String,
    until: Mono,
}

/// The assignment table. See the module docs.
#[derive(Debug, Clone)]
pub struct Table {
    epoch: String,
    policy: Policy,
    started: Mono,
    grace_closed: bool,
    expected: BTreeSet<String>,
    rows: BTreeMap<(String, u64), Row>,
    by_id: BTreeMap<String, (String, u64)>,
    hosts: BTreeMap<String, HostState>,
    cooldowns: BTreeMap<(String, u64, String), Cooldown>,
    /// Soft host-affinity preferences by `(repo, item)` (#18123).
    affinities: BTreeMap<(String, u64), SoftAffinity>,
    /// Fleet-wide fast-fail streaks by `(repo, item)` (#13919).
    fast_fails: BTreeMap<(String, u64), FastFailTally>,
    lineage: BTreeMap<(String, u64, String), LineageRecord>,
    /// Assignment ids that ended here (released, refused or expired), with
    /// when. A heartbeat built before the end can still list the step; it
    /// must not bring the row back (#13009). Bounded like `lineage`.
    ended_ids: BTreeMap<String, Mono>,
    expired_rows: Vec<ExpiredAssignment>,
    next_id: u64,
}

impl Table {
    /// An empty table for a server that started at `started` under `epoch`,
    /// with `expected` the host ids (fleet mode on) whose heartbeats end the
    /// grace window early.
    #[must_use]
    pub fn new(
        epoch: impl Into<String>,
        policy: Policy,
        started: Mono,
        expected: BTreeSet<String>,
    ) -> Self {
        Self {
            epoch: epoch.into(),
            policy,
            started,
            grace_closed: false,
            expected,
            rows: BTreeMap::new(),
            by_id: BTreeMap::new(),
            hosts: BTreeMap::new(),
            cooldowns: BTreeMap::new(),
            affinities: BTreeMap::new(),
            fast_fails: BTreeMap::new(),
            lineage: BTreeMap::new(),
            ended_ids: BTreeMap::new(),
            expired_rows: Vec::new(),
            next_id: 0,
        }
    }

    /// This server's epoch.
    #[must_use]
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// The table's policy.
    #[must_use]
    pub fn policy(&self) -> Policy {
        self.policy
    }

    /// Replace the hosts expected to heartbeat (a fleet-store reload).
    pub fn set_expected(&mut self, expected: BTreeSet<String>) {
        self.expected = expected;
    }

    /// The row for `(repo, item)`.
    #[must_use]
    pub fn row(&self, repo: &str, item: u64) -> Option<&Row> {
        self.rows.get(&(repo.to_string(), item))
    }

    /// What the record says about `(repo, item)` at `now` (#18047): the row
    /// that stands once expired rows are dropped, and whether the captain is
    /// still in its start-up grace window, when a [`None`] row may only mean
    /// a holder has not heartbeated yet. A reader's read: nothing is
    /// granted or renewed, and no row ends but by its own deadline, dropped
    /// here as every call drops it.
    pub fn held(&mut self, now: Mono, repo: &str, item: u64) -> Held {
        self.expire(now);
        let row = self.rows.get(&(repo.to_string(), item)).cloned();
        let grace = self.in_grace(now);
        Held { row, grace }
    }

    /// Every row, keyed by `(repo, item)`.
    #[must_use]
    pub fn rows(&self) -> &BTreeMap<(String, u64), Row> {
        &self.rows
    }

    /// The `(repo, item)` and row `assignment_id` names.
    #[must_use]
    pub fn row_by_id(&self, assignment_id: &str) -> Option<(&(String, u64), &Row)> {
        let key = self.by_id.get(assignment_id)?;
        self.rows.get_key_value(key)
    }

    /// The no-progress hold on `(repo, item, step)`, if one is in force at
    /// `now`.
    #[must_use]
    pub fn cooldown(&self, now: Mono, repo: &str, item: u64, step: &str) -> Option<Cooldown> {
        self.cooldowns
            .get(&(repo.to_string(), item, step.to_string()))
            .filter(|c| c.until > now)
            .cloned()
    }

    /// What the table last heard from `host`.
    #[must_use]
    pub fn host(&self, host: &str) -> Option<&HostState> {
        self.hosts.get(host)
    }

    /// The gauge snapshot at `now` (#12873): granted and live rows per host
    /// for every host with a row or a heartbeat within `fresh`, `0`
    /// included; the reported facts only for a fresh host; the held rows
    /// fleet-wide. A host that stopped heartbeating keeps its row counts
    /// while its rows last (they are the stale claims). Pure.
    #[must_use]
    pub fn host_gauges(&self, now: Mono, fresh: Duration) -> TableGauges {
        let mut gauges = TableGauges::default();
        for (host, state) in &self.hosts {
            if now.0.saturating_sub(state.last_seen.0) <= fresh {
                gauges.hosts.insert(
                    host.clone(),
                    HostGauges {
                        reported: Some(Reported {
                            free_slots: state.free_slots,
                            live_reported: state.live_reported,
                            oldest_live_started_at: state.oldest_live_started_at,
                        }),
                        ..HostGauges::default()
                    },
                );
            }
        }
        for row in self.rows.values() {
            match (&row.host, row.state) {
                (Some(host), RowState::Granted) => {
                    gauges.hosts.entry(host.clone()).or_default().granted += 1;
                }
                (Some(host), RowState::Live) => {
                    gauges.hosts.entry(host.clone()).or_default().live += 1;
                }
                _ => gauges.held += 1,
            }
        }
        gauges
    }

    /// Whether claims are still refused with `grace` at `now`. Closes the
    /// window for good once it has ended.
    pub fn in_grace(&mut self, now: Mono) -> bool {
        if self.grace_closed {
            return false;
        }
        let timed_out = now >= self.started.plus(self.policy.grace);
        let all_reported =
            !self.expected.is_empty() && self.expected.iter().all(|h| self.hosts.contains_key(h));
        if timed_out || all_reported {
            self.grace_closed = true;
            return false;
        }
        true
    }

    /// Remove every row whose deadline has passed at `now`.
    pub fn expire(&mut self, now: Mono) -> Expired {
        let mut expired = Expired::default();
        let dead: Vec<(String, u64)> = self
            .rows
            .iter()
            .filter(|(_, row)| row.deadline <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in dead {
            if let Some(row) = self.remove(&key) {
                match row.state {
                    RowState::Held => expired.holds += 1,
                    RowState::Relaunch { .. } => {
                        expired.holds += 1;
                        self.note_ended(&key, &row, PrevEnd::Released, now);
                    }
                    RowState::Granted | RowState::Live => {
                        expired.assignments += 1;
                        self.note_ended(&key, &row, PrevEnd::Expired, now);
                        let merge_slot_holder = (row.step == StepRole::ChampionMerge.as_str())
                            .then(|| self.merge_holder(&key.0).map(str::to_string))
                            .flatten();
                        if self.expired_rows.len() < EXPIRED_BUFFER_MAX {
                            self.expired_rows.push(ExpiredAssignment {
                                host: row.host,
                                repo: key.0,
                                item: key.1,
                                step: row.step,
                                assignment_id: row.assignment_id,
                                merge_slot_holder,
                            });
                        }
                    }
                }
            }
        }
        self.lineage.retain(|_, l| l.at.plus(LINEAGE_MAX_AGE) > now);
        self.ended_ids
            .retain(|_, at| at.plus(ENDED_ID_MAX_AGE) > now);
        // A streak is forgotten once its hold has been over for the
        // ladder's last rung (module docs), which also bounds the map.
        let forget = self.policy.no_progress[self.policy.no_progress.len() - 1];
        self.cooldowns.retain(|_, c| c.until.plus(forget) > now);
        self.affinities.retain(|_, a| a.until > now);
        self.fast_fails.retain(|_, t| t.stands(now));
        expired
    }

    /// The assignments that expired since the last call, oldest first. An
    /// expiry inside another call (a claim expires first) is kept here too,
    /// so none is missed; held rows are not assignments and are not listed
    /// (#12875).
    pub fn take_expired(&mut self) -> Vec<ExpiredAssignment> {
        std::mem::take(&mut self.expired_rows)
    }

    /// Record that `row`, at `key`, ended as `end`.
    fn note_ended(&mut self, key: &(String, u64), row: &Row, end: PrevEnd, now: Mono) {
        self.ended_ids.insert(row.assignment_id.clone(), now);
        while self.ended_ids.len() > LINEAGE_MAX {
            let oldest = self
                .ended_ids
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => self.ended_ids.remove(&id),
                None => break,
            };
        }
        let triple = (key.0.clone(), key.1, row.step.clone());
        let ended = self
            .lineage
            .get(&triple)
            .map_or(0, |l| l.ended)
            .saturating_add(1);
        self.lineage.insert(
            triple,
            LineageRecord {
                ended,
                prev_assignment_id: row.assignment_id.clone(),
                prev_end: end,
                at: now,
            },
        );
        while self.lineage.len() > LINEAGE_MAX {
            let oldest = self
                .lineage
                .iter()
                .min_by_key(|(_, l)| l.at)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.lineage.remove(&k),
                None => break,
            };
        }
    }

    /// Apply `host`'s heartbeat at `now`: record its slots and roles, and
    /// renew (or create) a live row for every step it lists. Returns whether
    /// the server is still in its grace window after this heartbeat.
    pub fn heartbeat(&mut self, now: Mono, host: &str, hb: &HeartbeatRequest) -> bool {
        self.hosts.insert(
            host.to_string(),
            HostState {
                free_slots: hb.free_slots,
                live_reported: u32::try_from(hb.live.len()).unwrap_or(u32::MAX),
                roles_ok: hb.roles_ok.iter().cloned().collect(),
                last_seen: now,
                oldest_live_started_at: hb.live.iter().filter_map(|l| l.started_at).min(),
            },
        );
        let deadline = now.plus(self.policy.assignment_ttl);
        for live in &hb.live {
            self.apply_live(host, live, deadline);
        }
        self.in_grace(now)
    }

    fn apply_live(&mut self, host: &str, live: &LiveStep, deadline: Mono) {
        let key = (live.repo.clone(), live.item);
        if let Some(row) = self.rows.get_mut(&key) {
            // A delayed heartbeat from the released session must not turn
            // its reservation back into a live assignment or shorten it.
            if matches!(row.state, RowState::Relaunch { .. }) {
                return;
            }
            match row.host.as_deref() {
                // A heartbeat naming another assignment, or an id-less step
                // that differs from a fresh grant's, was read before this
                // row was replaced (a step change through `claim`): it still
                // names the old step and must not flip the row back. The
                // next heartbeat carries the new id.
                Some(h) if h == host && is_stale_for(row, live) => {}
                Some(h) if h == host => {
                    row.state = RowState::Live;
                    row.deadline = deadline;
                    row.step.clone_from(&live.step);
                }
                // A held item this host now runs: it won the forge order,
                // so the row is its own again.
                None => {
                    row.host = Some(host.to_string());
                    row.state = RowState::Live;
                    row.deadline = deadline;
                    row.step.clone_from(&live.step);
                }
                // Another host's row: the forge decides that race; keep the
                // first holder.
                Some(_) => {}
            }
            return;
        }
        // An id this captain already ended: the heartbeat was built before
        // the end, and a row for it would hold the item (and the repo's
        // merge slot) until its lease ran out (#13009).
        if live
            .assignment_id
            .as_ref()
            .is_some_and(|id| self.ended_ids.contains_key(id))
        {
            return;
        }
        // A new row. Keep the worker's assignment id (a grant from before a
        // restart) so its later `release` / `refuse` still finds the row,
        // unless that id already names another row.
        let id = match &live.assignment_id {
            Some(id) if !id.is_empty() && !self.by_id.contains_key(id) => id.clone(),
            _ => self.new_id("l"),
        };
        self.insert(
            key,
            Row {
                host: Some(host.to_string()),
                step: live.step.clone(),
                assignment_id: id,
                state: RowState::Live,
                granted: live.assignment_id.is_some(),
                deadline,
            },
        );
    }

    /// Decide `host`'s claim of `(repo, item)` for `step` at `now`. No
    /// capacity check: the worker bounds its own claims (#12864).
    pub fn claim(
        &mut self,
        now: Mono,
        host: &str,
        repo: &str,
        item: u64,
        step: &str,
    ) -> ClaimDecision {
        self.claim_traced(now, host, repo, item, step).0
    }

    /// [`Self::claim`], plus the no-progress hold when a refusal came from
    /// it (#12551), not from another host's live claim that merely coexists
    /// with a hold.
    pub fn claim_traced(
        &mut self,
        now: Mono,
        host: &str,
        repo: &str,
        item: u64,
        step: &str,
    ) -> (ClaimDecision, Option<Cooldown>) {
        self.claim_with_inputs(now, host, repo, item, step, None)
    }

    /// [`Self::claim_traced`] for a claim that says what it sees (#16722,
    /// module docs): equal inputs to the triple's stored hold refuse
    /// [`RefusalReason::Unchanged`], changed ones drop the hold.
    pub fn claim_with_inputs(
        &mut self,
        now: Mono,
        host: &str,
        repo: &str,
        item: u64,
        step: &str,
        inputs: Option<&Inputs>,
    ) -> (ClaimDecision, Option<Cooldown>) {
        self.claim_with_version(now, host, repo, item, step, inputs, None)
    }

    /// [`Self::claim_with_inputs`] for a claim from daemon `version`
    /// (#17966, module docs): a worker-caused hold armed by an older daemon
    /// ends for it, and the claim goes on. `None` decides by inputs and time.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_with_version(
        &mut self,
        now: Mono,
        host: &str,
        repo: &str,
        item: u64,
        step: &str,
        inputs: Option<&Inputs>,
        version: Option<Version>,
    ) -> (ClaimDecision, Option<Cooldown>) {
        let mut cooled = None;
        let d = self.decide_claim(now, host, repo, item, step, inputs, version, &mut cooled);
        (d, cooled)
    }

    /// Compare `inputs` with the hold stored on `(repo, item, step)` at
    /// `now`, re-arming an ended hold on equal inputs and dropping it on
    /// changed ones (module docs).
    fn check_inputs(
        &mut self,
        now: Mono,
        repo: &str,
        item: u64,
        step: &str,
        inputs: Option<&Inputs>,
    ) -> InputCheck {
        let Some(inputs) = inputs else {
            return InputCheck::Unknown;
        };
        let triple = (repo.to_string(), item, step.to_string());
        let Some(c) = self
            .cooldowns
            .get(&triple)
            .filter(|c| c.worker_gate.is_none())
            .cloned()
        else {
            return InputCheck::Unknown;
        };
        let stored = c.inputs.as_ref();
        let champion_hold =
            matches!(c.set_by_outcome.as_str(), CHAMPION_HELD | "champion_first_hold");
        // A legacy issue no-op had no inputs. A confirmed release gets a
        // first look even then. Failures and worker holds stay independent.
        let park_cleared = step == "champion_promote"
            && c.set_by_outcome == "noop"
            && input_fingerprint::issue_kind(&inputs.kind)
            && inputs.fingerprint.hold_observation.is_some_and(|seen| {
                seen.changed_since(stored.and_then(|s| s.fingerprint.hold_observation))
            });
        let comparison = if park_cleared
            || (champion_hold && step == "champion_merge" && inputs.releases_hold(stored))
        {
            Comparison::Changed
        } else {
            stored.map_or(Comparison::Incomparable, |s| s.compare_claim(inputs, step))
        };
        match comparison {
            Comparison::Incomparable => InputCheck::Unknown,
            Comparison::Changed => {
                self.cooldowns.remove(&triple);
                InputCheck::Changed
            }
            Comparison::Equal if c.until > now => InputCheck::Unchanged(Box::new(c)),
            // The forge ladder already spaces mandatory issue rechecks
            // (#12513). Equal inputs never extend their captain deadline.
            Comparison::Equal if step == "champion_promote" => InputCheck::Unknown,
            Comparison::Equal => {
                // A `ci_wait` hold re-arms flat and keeps its streak: CI
                // changes the inputs on its own schedule, and a refused host
                // re-checks only when this retry ends (module docs).
                let ci_wait = c.set_by_outcome == CI_WAIT_OUTCOME;
                // The backoff is bounded (module docs): a hold that was
                // already at the last rung ends by time, so the item gets
                // the run the time-only ladder gives it there.
                let at_cap =
                    usize::try_from(c.streak).is_ok_and(|s| s >= self.policy.no_progress.len());
                if !ci_wait && at_cap {
                    return InputCheck::Unknown;
                }
                // A `ci_wait` hold is bounded too, by its total time on the
                // same inputs ([`CI_WAIT_INPUT_CAP`]): a wait that ends on
                // time alone would otherwise re-arm forever.
                if ci_wait && c.armed_at.plus(CI_WAIT_INPUT_CAP) <= now {
                    return InputCheck::Unknown;
                }
                let (streak, hold) = if ci_wait {
                    (c.streak, self.policy.ci_wait)
                } else {
                    let streak = c.streak.saturating_add(1);
                    (streak, self.policy.no_progress_hold(streak))
                };
                if hold.is_zero() {
                    return InputCheck::Unknown;
                }
                let rearmed = Cooldown {
                    until: now.plus(hold),
                    streak,
                    ..c
                };
                self.cooldowns.insert(triple, rearmed.clone());
                InputCheck::Unchanged(Box::new(rearmed))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_claim(
        &mut self,
        now: Mono,
        host: &str,
        repo: &str,
        item: u64,
        step: &str,
        inputs: Option<&Inputs>,
        version: Option<Version>,
        cooled: &mut Option<Cooldown>,
    ) -> ClaimDecision {
        self.expire(now);
        if self.in_grace(now) {
            let end = self.started.plus(self.policy.grace);
            return refused(RefusalReason::Grace, None, now.secs_until(end, 1));
        }
        let key = (repo.to_string(), item);
        // Whether this claim replaces the host's own row on the item with a
        // different step (see the module docs).
        let mut replaces_own = false;
        // A grant offered through `next` (no inputs) is still refused when
        // the worker's own claim of it shows nothing changed since the last
        // no-progress run (#16722).
        if let Some(row) = self
            .rows
            .get(&key)
            .filter(|row| row.host.as_deref() == Some(host) && row.step == step)
        {
            match row.state {
                RowState::Relaunch { ready_at } if now < ready_at => {
                    return held_by_row(row, now.secs_until(ready_at, 1));
                }
                _ => {}
            }
            if let InputCheck::Unchanged(c) = self.check_inputs(now, repo, item, step, inputs) {
                if let Some(old) = self.remove(&key) {
                    self.note_ended(&key, &old, PrevEnd::Released, now);
                }
                let retry = now.secs_until(c.until, 1);
                *cooled = Some(*c);
                return refused(RefusalReason::Unchanged, None, retry);
            }
        }
        if let Some(row) = self.rows.get_mut(&key) {
            let own = row.host.as_deref() == Some(host) && row.state != RowState::Held;
            if own && row.step == step {
                // Idempotent: the same host asking again for the same
                // (item, step) gets the same assignment id back, renewed.
                if matches!(row.state, RowState::Relaunch { .. }) {
                    row.state = RowState::Granted;
                    row.deadline = now.plus(self.policy.assignment_ttl);
                } else {
                    row.deadline = row.deadline.max(now.plus(self.policy.assignment_ttl));
                }
                return ClaimDecision::Granted {
                    assignment_id: row.assignment_id.clone(),
                    ttl_s: self.policy.assignment_ttl.as_secs(),
                    renewed: true,
                    lineage: None,
                };
            }
            if !own {
                let retry = now.secs_until(row.deadline, 1).min(HELD_RETRY_MAX_SECS);
                return held_by_row(row, retry);
            }
            replaces_own = true;
        }
        // A park was ordered for this item (#13919): no host draws it while
        // the park stands. The hold ends when the parking worker says the park
        // ended (`end_fast_fail_park`: TTL expiry, an operator's clear, or no
        // park made), and at the latest `FAST_FAIL_PARK_HOLD` after the order.
        if let Some(until) = self
            .fast_fails
            .get(&(repo.to_string(), item))
            .filter(|t| t.stands(now))
            .and_then(|t| t.ordered)
            .map(|at| at.plus(FAST_FAIL_PARK_HOLD))
        {
            let retry = now.secs_until(until, 1);
            return refused(RefusalReason::Held, None, retry);
        }
        // Equal inputs to the last no-progress run refuse; changed ones lift
        // the hold (#16722).
        if let InputCheck::Unchanged(c) = self.check_inputs(now, repo, item, step, inputs) {
            let retry = now.secs_until(c.until, 1);
            *cooled = Some(*c);
            return refused(RefusalReason::Unchanged, None, retry);
        }
        // The fleet-wide no-progress hold (#12541): whoever asks.
        let cooldown = self.cooldown(now, repo, item, step);
        if let Some(c) = cooldown.as_ref().filter(|c| !c.superseded_by(version)) {
            let retry = now.secs_until(c.until, 1);
            *cooled = cooldown;
            return refused(RefusalReason::Held, None, retry);
        }
        let Ok(parsed) = step.parse::<StepRole>() else {
            return refused(RefusalReason::NotEligible, None, NOT_ELIGIBLE_RETRY_SECS);
        };
        if parsed == StepRole::ChampionMerge {
            let merge = StepRole::ChampionMerge.as_str();
            if let Some(row) = self
                .rows
                .iter()
                .find(|(k, row)| k.0 == repo && row.step == merge && **k != key)
                .map(|(_, row)| row)
            {
                let retry = now.secs_until(row.deadline, 1).min(HELD_RETRY_MAX_SECS);
                return held_by_row(row, retry);
            }
        }
        if let Some(state) = self.hosts.get(host) {
            if !state.roles_ok.contains(parsed.role_name()) {
                return refused(RefusalReason::NotEligible, None, NOT_ELIGIBLE_RETRY_SECS);
            }
        }
        // #18123: soft host affinity after a progressing release. While no
        // active row stands on `(repo, item)` and the affinity window holds,
        // another host waits only when `preferred_host` has a fresh heartbeat,
        // admits `step`'s role in `roles_ok`, and reported free capacity
        // (`free_slots > 0`). Any missing condition falls open immediately.
        if !replaces_own {
            if let Some(affinity) = self
                .affinities
                .get(&key)
                .filter(|a| now < a.until && a.preferred_host != host)
            {
                let preferred_ready =
                    self.hosts
                        .get(&affinity.preferred_host)
                        .is_some_and(|preferred| {
                            now.0.saturating_sub(preferred.last_seen.0) <= HEARTBEAT_FRESH
                                && preferred.free_slots > 0
                                && preferred.roles_ok.contains(parsed.role_name())
                        });
                if preferred_ready {
                    let retry = now.secs_until(affinity.until, 1);
                    return refused(
                        RefusalReason::Held,
                        Some(affinity.preferred_host.clone()),
                        retry,
                    );
                }
            }
        }
        // No capacity check here (#12864): the worker asked only because it
        // has a free slot by its own limits.
        if replaces_own {
            if let Some(old) = self.remove(&key) {
                self.note_ended(&key, &old, PrevEnd::Released, now);
            }
        }
        let triple = (repo.to_string(), item, step.to_string());
        // Commit the bypass only once the claim has passed every grant check.
        if let Some(c) = self
            .cooldowns
            .get_mut(&triple)
            .filter(|c| c.superseded_by(version))
        {
            c.until = c.until.min(now);
            c.worker_gate = None;
            c.daemon_version = None;
        }
        let lineage = self.lineage.get(&triple).map(|l| Lineage {
            attempt: l.ended,
            prev_assignment_id: l.prev_assignment_id.clone(),
            prev_end: l.prev_end,
        });
        let id = self.new_id("a");
        self.insert(
            key,
            Row {
                host: Some(host.to_string()),
                step: step.to_string(),
                assignment_id: id.clone(),
                state: RowState::Granted,
                granted: true,
                deadline: now.plus(self.policy.assignment_ttl),
            },
        );
        ClaimDecision::Granted {
            assignment_id: id,
            ttl_s: self.policy.assignment_ttl.as_secs(),
            renewed: false,
            lineage,
        }
    }

    /// Granted and live rows `host` holds.
    #[must_use]
    pub fn held_by(&self, host: &str) -> u32 {
        let n = self
            .rows
            .values()
            .filter(|r| r.state != RowState::Held && r.host.as_deref() == Some(host))
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Apply `host`'s `refuse` of `assignment_id` for `reason` at `now`.
    /// [`REFUSE_CLAIM_LOST`] holds the row for the forge lease TTL. A
    /// `ci_pending` refuse (a step the worker would not spawn while CI is
    /// still running at its head, #15972) drops the row like any stale
    /// reason and arms the flat [`Policy::ci_wait`] hold a
    /// [`CI_WAIT_OUTCOME`] release arms (#15981), so the item is not
    /// offerable again at once. Every other reason just drops the row.
    pub fn refuse(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        reason: &str,
    ) -> RefuseOutcome {
        self.refuse_for_relaunch(now, host, assignment_id, reason, None)
    }

    /// An interrupted relaunch keeps its host reservation through the next
    /// local cooldown. A lost forge claim still takes the external lease hold.
    pub fn refuse_for_relaunch(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        reason: &str,
        relaunch_in_s: Option<u64>,
    ) -> RefuseOutcome {
        let Some(key) = self.own_key(host, assignment_id) else {
            return RefuseOutcome::Unknown;
        };
        if reason == REFUSE_CLAIM_LOST {
            let hold_ttl = self.policy.hold_ttl;
            if let Some(row) = self.rows.get_mut(&key) {
                let granted = row.granted;
                row.host = None;
                row.state = RowState::Held;
                row.deadline = now.plus(hold_ttl);
                return RefuseOutcome::Held { granted };
            }
            return RefuseOutcome::Unknown;
        }
        if let Some(wait) = relaunch_in_s {
            if let Some(row) = self.rows.get_mut(&key) {
                row.reserve_relaunch(now, wait);
                return RefuseOutcome::Reserved;
            }
        }
        if let Some(row) = self.remove(&key) {
            self.note_ended(&key, &row, PrevEnd::Released, now);
            if reason == crate::sweep_registry::step_spawn::CI_PENDING_REASON {
                let (repo, item) = key;
                self.arm_ci_wait(now, (repo, item, row.step), assignment_id, None);
            }
        }
        RefuseOutcome::Dropped
    }

    /// Apply `host`'s `release` of `assignment_id` as a progressing one (no
    /// cooldown). `true` when the row was this host's and is now gone.
    pub fn release(&mut self, host: &str, assignment_id: &str) -> bool {
        match self.own_key(host, assignment_id) {
            Some(key) => self.remove(&key).is_some(),
            None => false,
        }
    }

    /// Apply `host`'s `release` of `assignment_id` with the step's
    /// `outcome` at `now`: drop the row, then clear the item's holds when
    /// the outcome moved it ([`release_progressed`]), or arm the next rung
    /// of the no-progress hold on its `(repo, item, step)` when it did not
    /// (module docs). `true` when the row was this host's and is now gone.
    pub fn release_outcome(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        outcome: &str,
    ) -> bool {
        self.release_ordered(now, host, assignment_id, outcome)
            .known
    }

    /// [`Self::release_outcome`], also saying whether this release makes the
    /// releasing worker park the item (#13919). An attributable fast-failure
    /// release ([`FAST_FAIL_OUTCOME`]) adds to the item's fleet-wide streak,
    /// whichever host sent it; the [`FAST_FAIL_PARK_THRESHOLD`]-th orders the
    /// park, once. A progressing release, or any other non-progress outcome
    /// (excluding neutral releases such as `ci_wait` and `seat_busy`),
    /// ends the streak.
    pub fn release_ordered(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        outcome: &str,
    ) -> Released {
        self.release_for_relaunch(now, host, assignment_id, outcome, None, None, None, None)
    }

    /// [`Self::release_ordered`] for a release that says what the run saw
    /// (#16722): a no-progress or `ci_wait` hold it arms stores `inputs`, so
    /// a later claim with equal ones is refused (module docs).
    pub fn release_with_inputs(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        outcome: &str,
        inputs: Option<Inputs>,
    ) -> Released {
        self.release_for_relaunch(now, host, assignment_id, outcome, inputs, None, None, None)
    }

    /// [`Self::release_with_inputs`] for a release that may also ask the
    /// captain to keep the item for `host` for `relaunch_in_s` (#16601): a
    /// [`RATE_LIMITED_OUTCOME`] release whose step the host will relaunch
    /// in the worktree the refused launch left. The row stays the host's,
    /// reserved through the cooldown and a bounded pickup window. The host
    /// may reclaim it after the cooldown. `host_lost` ends it immediately.
    ///
    /// `gate` is the bounded gate a Champion `requeued` / `skipped` stop
    /// named (#17966): a no-progress release at one of
    /// [`WORKER_CAUSED_GATES`] arms the first rung whatever the streak and
    /// records `daemon_version`, so a claim from a newer daemon ends it.
    /// `None` for either keeps the release as before.
    #[allow(clippy::too_many_arguments)]
    pub fn release_for_relaunch(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        outcome: &str,
        inputs: Option<Inputs>,
        relaunch_in_s: Option<u64>,
        gate: Option<&str>,
        daemon_version: Option<Version>,
    ) -> Released {
        let none = Released {
            known: false,
            park: false,
        };
        let Some(key) = self.own_key(host, assignment_id) else {
            return none;
        };
        if let Some(wait) = relaunch_in_s.filter(|_| outcome.trim() == RATE_LIMITED_OUTCOME) {
            if let Some(row) = self.rows.get_mut(&key) {
                row.reserve_relaunch(now, wait);
                return Released {
                    known: true,
                    park: false,
                };
            }
        }
        let Some(row) = self.remove(&key) else {
            return none;
        };
        let park = self.note_fast_fail(&key, now, outcome);
        Released {
            known: self.finish_release(
                now,
                key,
                row,
                assignment_id,
                outcome,
                inputs,
                gate,
                daemon_version,
            ),
            park,
        }
    }

    /// Fold `outcome` into `key`'s fast-fail streak; whether it orders the park.
    fn note_fast_fail(&mut self, key: &(String, u64), now: Mono, outcome: &str) -> bool {
        let outcome = outcome.trim();
        // These outcomes leave the item's failure history intact.
        if [
            HOST_LOST_OUTCOME,
            CI_WAIT_OUTCOME,
            PROVIDER_EXHAUSTED_OUTCOME,
            RATE_LIMITED_OUTCOME,
            SANDBOX_UNAVAILABLE_OUTCOME,
            BROKER_UNAVAILABLE_OUTCOME,
            HOST_CHECKOUT_REQUIRED_OUTCOME,
            crate::session_exec::refusal::SEAT_BUSY_REASON,
        ]
        .contains(&outcome)
        {
            return false;
        }
        if outcome != FAST_FAIL_OUTCOME {
            self.fast_fails.remove(key);
            return false;
        }
        let prior = self.fast_fails.get(key).copied().filter(|t| t.stands(now));
        let count = prior.map_or(0, |t| t.count).saturating_add(1);
        let ordered_at = prior.and_then(|t| t.ordered);
        let park = ordered_at.is_none() && count >= FAST_FAIL_PARK_THRESHOLD;
        self.fast_fails.insert(
            key.clone(),
            FastFailTally {
                count,
                last: now,
                // A later release of a step that was already running does not
                // extend the hold: it runs from the order.
                ordered: ordered_at.or(park.then_some(now)),
            },
        );
        park
    }

    /// The park of `(repo, item)` ended on a worker, or the ordered worker
    /// made none (#13919): forget the item's fast-fail streak and its park
    /// order, so the next claim is answered on its merits and a later streak
    /// counts from zero. Sent on a quarantine's TTL expiry and on an
    /// operator's `quarantine clear`, which is what keeps both true to the
    /// park comment.
    ///
    /// The no-progress hold is the ladder's backoff for an item that keeps
    /// failing, so only an explicit operator override lifts it (#14047):
    /// [`ParkEndCause::Cleared`] drops the hold of every step of the item and
    /// resets its streak (the same effect as a progressing release);
    /// [`ParkEndCause::Expired`] leaves it standing. Whether there was a
    /// streak or hold to forget.
    pub fn end_fast_fail_park(&mut self, repo: &str, item: u64, cause: ParkEndCause) -> bool {
        let mut known = self.fast_fails.remove(&(repo.to_string(), item)).is_some();
        if cause == ParkEndCause::Cleared {
            let before = self.cooldowns.len();
            self.cooldowns
                .retain(|(r, i, _), _| !(r == repo && *i == item));
            known |= self.cooldowns.len() != before;
        }
        known
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_release(
        &mut self,
        now: Mono,
        key: (String, u64),
        row: Row,
        assignment_id: &str,
        outcome: &str,
        inputs: Option<Inputs>,
        gate: Option<&str>,
        daemon_version: Option<Version>,
    ) -> bool {
        let outcome = outcome.trim();
        let host_lost = outcome == HOST_LOST_OUTCOME;
        let provider_refused = matches!(outcome, PROVIDER_EXHAUSTED_OUTCOME | RATE_LIMITED_OUTCOME);
        let end = if host_lost {
            PrevEnd::HostLost
        } else {
            PrevEnd::Released
        };
        self.note_ended(&key, &row, end, now);
        let (repo, item) = key;
        // Host or seat failures end the row without a fleet-wide hold, so
        // another worker can pick the item on its next draw: a lost host
        // (#12876), an exhausted seat (#13966), a rate-limited one (#16599),
        // a seat whose sandbox refused every tool call (#14506), or a Champion
        // session placed where its status broker (#16588) or the revert
        // watch of a protected merge (#16710) is unreachable.
        if host_lost
            || provider_refused
            || outcome == SANDBOX_UNAVAILABLE_OUTCOME
            || outcome == BROKER_UNAVAILABLE_OUTCOME
            || outcome == HOST_CHECKOUT_REQUIRED_OUTCOME
            || outcome == crate::session_exec::refusal::SEAT_BUSY_REASON
        {
            return true;
        }
        let ci_wait = outcome == CI_WAIT_OUTCOME;
        let worker_gate = gate
            .filter(|g| {
                (ci_wait || INPUT_HOLD_OUTCOMES.contains(&outcome)) && worker_caused_gate(g)
            })
            .map(|g| g.trim().to_string());
        if ci_wait && worker_gate.is_none() {
            self.arm_ci_wait(now, (repo, item, row.step), assignment_id, inputs);
            return true;
        }
        if release_progressed(outcome) {
            self.cooldowns
                .retain(|(r, i, _), _| !(*r == repo && *i == item));
            if !self.policy.soft_affinity.is_zero() {
                if let Some(host) = row.host {
                    self.record_affinity((repo, item), host, now.plus(self.policy.soft_affinity));
                }
            }
            return true;
        }
        let triple = (repo, item, row.step);
        let inputs = inputs.filter(|_| {
            worker_gate.is_none()
                && (outcome == CHAMPION_HELD || INPUT_HOLD_OUTCOMES.contains(&outcome))
        });
        let prior_streak = self.cooldowns.get(&triple).map_or(0, |c| c.streak);
        // A release the worker caused (#17966) is no verdict on the item: the
        // first rung whatever the streak, and the streak as it was, so the
        // item's own climb resumes where it stopped. The hold keeps the gate
        // and the releasing daemon's version.
        let daemon_version = daemon_version.filter(|_| worker_gate.is_some());
        let (streak, hold) = if worker_gate.is_some() {
            let hold = if ci_wait {
                self.policy.ci_wait
            } else {
                self.policy.no_progress[0]
            };
            (prior_streak, hold)
        } else {
            let streak = prior_streak.saturating_add(1);
            (streak, self.policy.no_progress_hold(streak))
        };
        if hold.is_zero() {
            return true;
        }
        self.cooldowns.insert(
            triple,
            Cooldown {
                until: now.plus(hold),
                streak,
                set_by_outcome: outcome.to_string(),
                set_by_assignment_id: assignment_id.to_string(),
                inputs,
                armed_at: now,
                worker_gate,
                daemon_version,
            },
        );
        true
    }

    /// Arm the flat [`Policy::ci_wait`] hold on `(repo, item, step)` for the
    /// assignment that waited on CI: a [`CI_WAIT_OUTCOME`] release, or a
    /// `ci_pending` refuse ([`Self::refuse`], #15981). The hold never
    /// climbs the ladder on release (the streak is kept as it was) and never
    /// shortens a longer hold already in force; a zero `ci_wait` arms
    /// nothing. The hold keeps `inputs` (none: time-only) when it is this
    /// `ci_wait` hold or a longer `ci_wait` / no-progress one; a longer
    /// failure hold keeps none. A later claim with equal ones re-arms a
    /// `ci_wait` hold at the same flat duration, never up the ladder
    /// (#16722).
    fn arm_ci_wait(
        &mut self,
        now: Mono,
        triple: (String, u64, String),
        assignment_id: &str,
        inputs: Option<Inputs>,
    ) {
        if self.policy.ci_wait.is_zero() {
            return;
        }
        let until = now.plus(self.policy.ci_wait);
        match self.cooldowns.get_mut(&triple) {
            // A longer hold stands. It takes the inputs only when it is one
            // that may carry them (a `ci_wait` or no-progress hold): a
            // failure's hold stays time-only, never re-armed by equal inputs
            // (#16722).
            Some(prior) if prior.until >= until => {
                let carries = prior.set_by_outcome == CI_WAIT_OUTCOME
                    || INPUT_HOLD_OUTCOMES.contains(&prior.set_by_outcome.as_str());
                if carries && prior.worker_gate.is_none() {
                    prior.inputs = inputs;
                }
            }
            prior => {
                let streak = prior.map_or(0, |c| c.streak);
                self.cooldowns.insert(
                    triple,
                    Cooldown {
                        until,
                        streak,
                        set_by_outcome: CI_WAIT_OUTCOME.to_string(),
                        set_by_assignment_id: assignment_id.to_string(),
                        inputs,
                        armed_at: now,
                        worker_gate: None,
                        daemon_version: None,
                    },
                );
            }
        }
    }

    /// The assignment id of the repo's `champion_merge` row, if any (#13009):
    /// what a span reports so a holder that outlives its release shows.
    #[must_use]
    pub fn merge_holder(&self, repo: &str) -> Option<&str> {
        let merge = StepRole::ChampionMerge.as_str();
        self.rows
            .iter()
            .find(|(k, row)| k.0 == repo && row.step == merge)
            .map(|(_, row)| row.assignment_id.as_str())
    }

    fn own_key(&self, host: &str, assignment_id: &str) -> Option<(String, u64)> {
        let key = self.by_id.get(assignment_id)?;
        let row = self.rows.get(key)?;
        (row.host.as_deref() == Some(host) && row.state != RowState::Held).then(|| key.clone())
    }

    fn new_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        let epoch: String = self.epoch.chars().take(8).collect();
        format!("{prefix}-{epoch}-{}", self.next_id)
    }

    fn record_affinity(&mut self, key: (String, u64), preferred_host: String, until: Mono) {
        self.affinities.insert(
            key,
            SoftAffinity {
                preferred_host,
                until,
            },
        );
        while self.affinities.len() > LINEAGE_MAX {
            let oldest = self
                .affinities
                .iter()
                .min_by_key(|(_, a)| a.until)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.affinities.remove(&k),
                None => break,
            };
        }
    }

    fn insert(&mut self, key: (String, u64), row: Row) {
        self.affinities.remove(&key);
        self.by_id.insert(row.assignment_id.clone(), key.clone());
        self.rows.insert(key, row);
    }

    fn remove(&mut self, key: &(String, u64)) -> Option<Row> {
        let row = self.rows.remove(key)?;
        self.by_id.remove(&row.assignment_id);
        Some(row)
    }
}

fn refused(reason: RefusalReason, held_by: Option<String>, retry_after_s: u64) -> ClaimDecision {
    ClaimDecision::Refused {
        reason,
        held_by,
        holder_assignment_id: None,
        retry_after_s,
    }
}

/// A `held` refusal naming the live row that holds the item (#12740).
fn held_by_row(row: &Row, retry_after_s: u64) -> ClaimDecision {
    ClaimDecision::Refused {
        reason: RefusalReason::Held,
        held_by: row.host.clone(),
        // A claim-lost hold has no host, so no holder either.
        holder_assignment_id: row.host.as_ref().map(|_| row.assignment_id.clone()),
        retry_after_s,
    }
}

#[cfg(test)]
#[path = "table_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "table_input_tests.rs"]
mod input_tests;

/// Whether `live` predates `row`'s grant: it carries a different assignment
/// id, or none while the row is a fresh grant for another step.
fn is_stale_for(row: &Row, live: &LiveStep) -> bool {
    row.granted
        && match live.assignment_id.as_deref() {
            Some(id) => id != row.assignment_id,
            None => row.state == RowState::Granted && live.step != row.step,
        }
}
