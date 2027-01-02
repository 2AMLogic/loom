//! The step tick (#11909; design #11894 §4.2): the work finder's only item
//! dispatch path.
//!
//! Each tick, for every free slot:
//!
//! 1. **Draw an item** from one pool of every actionable item across the
//!    host's workspaces ([`ItemDraw::try_next`], `loom-draw/v3`, seeded per
//!    draw, #12185). An item's weight is its priority and age scaled by its
//!    repo's roster weight, backlog and in-flight count
//!    ([`super::item_draw::pool_weights`]); there is no separate workspace
//!    draw. A [`DrawError::WeightOverflow`] ends the tick's draws and is
//!    recorded on the record, never only logged.
//! 2. **Gate**: by default one Champion merge per repo at a time (design §6);
//!    `champion.mergeConcurrencyPerRepo` raises it (#13026). A repo's merge
//!    steps leave the pool *before* they are drawn once the repo's merges in
//!    flight reach that number (#12494): merges this host or a peer runs
//!    ([`exclude_claimed`]), or ones this tick spawned ([`ItemDraw::close_steps`]). So a merge-blocked
//!    item costs no draw and no pass; the tick counts it as `merge_deferred`.
//! 3. **Claim and spawn** through the [`StepSpawner`] (the registry's step
//!    spawn, #11906): the role's resolvers and pool gate, then the claim.
//!
//! Slots are filled in **rounds** (#12298): each round draws one candidate
//! for each of up to `spawn_concurrency` open slots, never two in one repo,
//! runs the gates for all of them in draw order (the round's earlier
//! candidates count as admitted), and hands the batch to
//! [`StepSpawner::spawn_batch`], which may spawn them at once. The answers
//! are applied in draw order. So the claim and the step ledger stay per
//! item and ordered within a repo, a repo spawns at most one step per round,
//! and with a concurrency of 1 the tick is the serial one. The draws are
//! the pool's draws in order: one that lands in a repo the round already
//! holds starts the next round instead of being put back.
//!
//! A refused gate or claim is a **pass**: draw again, up to
//! [`MAX_DRAWS_PER_SLOT`] draws in one slot and [`MAX_PASSES_PER_TICK`]
//! passes in the tick. Every pass is counted by its reason. The tick fills
//! every free slot: the cap is the operator's `maxConcurrent` and nothing
//! else (#12406).
//!
//! A **lost claim** ([`REFUSAL_CLAIM_LOST`]: a peer claimed the item first)
//! is a cheap pass (#12410): the item has already left the tick's pool (draws
//! are without replacement), and the slot draws again at once, but the loss
//! spends neither the tick's [`MAX_PASSES_PER_TICK`] nor the slot's
//! [`MAX_DRAWS_PER_SLOT`]. Losing is a fact about a peer, not about this
//! host's gates, so on a fleet where every host draws the same heavy items it
//! must not starve the tick of attempts. It has its own bound,
//! [`MAX_FREE_CLAIM_LOST_PER_TICK`], past which a loss is an ordinary pass.
//!
//! Every tick also says why its draw loop stopped ([`TickStop`], the tick
//! span's `loom.dispatch.stop`) and how many slots it could fill
//! (`loom.dispatch.budget`), so a tick with free slots and few attempts names
//! its limit.
//!
//! A **captain refusal** (#12450, fleet dispatch on): `captain_held`,
//! `captain_cooldown`, `skipped_unchanged` (#16722) and
//! `captain_not_eligible` are cheap passes made
//! with no forge call. They draw on their own bound,
//! [`MAX_FREE_CAPTAIN_REFUSALS_PER_TICK`], not on the lost-claim one (#12700):
//! the captain's highest-weight cooled-down items are drawn first every tick,
//! and spending passes on them ended every tick at `pass_limit` with its
//! slots empty. `captain_cap` ends
//! the tick's draws, since the captain would refuse every later claim the
//! same way; only an older captain sends it, since #12864 the captain
//! applies no capacity limit and the worker's own budget is the only one. In fleet-dispatch fallback ([`StepTickLimits::fallback`]) no
//! loss is free.
//!
//! A **running-CI refusal** ([`REFUSAL_CI_PENDING`], #15972: a Judge step
//! whose head's CI is still running, refused at spawn before any claim) is a
//! cheap pass on its own bound, [`MAX_FREE_CI_PENDING_PER_TICK`], for the
//! same reason: a repo with dozens of PRs in CI would otherwise end every
//! tick at `pass_limit` with its slots empty. The ledger cools each refused
//! pair, so the same PR is not drawn again before the cooldown ends.
//!
//! An **excluded-runtime refusal** ([`REFUSAL_RUNTIME_EXCLUDED`], #17336: an
//! independent second review drawn on a runtime the first approval already
//! used, #16709) is a cheap pass on its own bound,
//! [`MAX_FREE_RUNTIME_EXCLUDED_PER_TICK`]. It is refused at spawn before any
//! lock, claim or session, and while every other runtime is out of quota the
//! same Judge PRs stay at the top of the weighted draw: charged as ordinary
//! passes, ~32 of them ended every tick at `pass_limit` with Claude-eligible
//! work behind them unreached. The refusal is still counted in
//! [`TickReport`]'s pass counts and reads as a `HostConstraint` row. The ledger
//! cools each refused pair (`step_end::ledger_reason`), so steady state is one
//! draw per pair per cooldown, not one per tick.
//!
//! An **unverifiable claim** ([`REFUSAL_CLAIM_UNVERIFIED`]) is the exception
//! to "draw again" (#12260): the pre-claim's lease reads and post run on the
//! forge owner's writer installation, so when one cannot be verified (in
//! practice, that installation is rate-limited) every other draw of the
//! same owner fails the same way. Every workspace of that owner leaves the
//! draw for the rest of the tick; other owners keep drawing.
//!
//! A **content-creation block** (#17575, [`REFUSAL_CONTENT_BLOCKED`]: the
//! pre-claim's lease comment was refused because GitHub blocked content
//! creation) is the fleet's, not one owner's: the refusal told the captain,
//! which holds every host's claim, and every workspace leaves the draw for
//! the rest of the tick. So does the captain's own [`REFUSAL_CAPTAIN_WRITE_HELD`]
//! while that hold stands, and its [`REFUSAL_CAPTAIN_WRITE_QUEUED`] while the
//! writer identity's content-creation budget is out (#17578) — cheap passes,
//! since no forge call ran.
//!
//! A **spawn that outlasts the tick's wait** ([`SpawnResult::Pending`],
//! #14560, [`super::spawn_wait`]) ends the tick's draws and keeps its slot. Its
//! workspace waits in later ticks ([`StepWorkspace::spawn_pending`]) until the
//! attempt settles.
//!
//! Pure over its inputs: the listing, the classification and the weighing
//! happen before ([`super::gather`]), and the spawn is the caller's. That
//! is what lets one test drive a whole tick with a fake forge and a fake
//! spawner.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};

use super::item_draw::{
    Candidate, DrawError, DrawRecord, ItemDraw, PoolKnobs, RepoTerms, SeedKey, Weighing,
};
use super::spawn_wait::{HOLD_SPAWN_WAIT, SPAWN_PENDING};
use crate::observability::pick_decision::{item_draw_record, ItemDrawPool, ItemDrawWorkspace};
use crate::step_role::StepRole;
use crate::sweep_registry::step_spawn::draw_claims::DrawClaims;
use crate::sweep_registry::step_spawn::{StepDrawTerms, StepSpawnRequest};
use crate::telemetry::kinds::pick_decision::{PickItemExclusion, PickSkipReason};
use crate::types::QueueDisposition as Qd;
use crate::work_finder::affected_files::{defer_detail, OverlapGate};
use crate::work_finder::halt_cause::HaltCause;
use crate::work_finder::ready_queue::TickQueueRow;
use crate::work_finder::step_item::{Lane, PassReason, Step};
use crate::work_finder::RepoDepth;
use crate::work_finder::{CapacityWait, PriorityCandidate, TickReport};

/// The checkout's installed helper cannot enforce Builder worktree ownership.
pub(crate) const REFUSAL_INSTALL_INCOMPATIBLE: &str = "install_incompatible";

/// At most this many item draws fill one slot (design §4.2 step 4).
pub const MAX_DRAWS_PER_SLOT: u32 = 8;
/// At most this many passes in one tick (design §4.2 step 4).
pub const MAX_PASSES_PER_TICK: u32 = 32;

/// At most this many `claim_lost` refusals in one tick are free (#12410):
/// they spend no pass and no slot draw. Past it a loss is an ordinary pass,
/// so a tick's draws stay bounded (`MAX_PASSES_PER_TICK` +
/// `MAX_FREE_CLAIM_LOST_PER_TICK` refusals) while each loss still costs a
/// claim subprocess.
pub const MAX_FREE_CLAIM_LOST_PER_TICK: u32 = 16;
/// At most this many captain refusals (`held`, `cooldown`, `not_eligible`) in
/// one tick are free (#12700): they spend no pass and no slot draw. Unlike a
/// lost claim, a captain refusal makes no forge call (one RPC to the
/// captain), so its bound is separate and larger; the lost-claim bound, and
/// the writer reads behind it, are unchanged. Draws stay without
/// replacement, so a tick also stops when its pool drains.
pub const MAX_FREE_CAPTAIN_REFUSALS_PER_TICK: u32 = 128;
/// The spawn refusal of a Champion merge step no host-checkout session could
/// take (#16588, `sweep_registry::step_spawn`): a host constraint.
pub const REFUSAL_BROKER_UNAVAILABLE: &str =
    crate::forge_merge_queue::status_route::BROKER_UNAVAILABLE_REASON;
/// The spawn refusal of a protected merge no host-checkout session could
/// take (#16710): the same host constraint.
pub const REFUSAL_HOST_CHECKOUT_REQUIRED: &str =
    crate::main_ci_watch::placement::HOST_CHECKOUT_REQUIRED_REASON;

/// The spawn refusal of a Judge step whose head's CI is still running
/// (#15972, `sweep_registry::step_spawn::CI_PENDING_REASON`): a cheap pass
/// like a captain refusal.
pub const REFUSAL_CI_PENDING: &str = crate::sweep_registry::step_spawn::CI_PENDING_REASON;
/// At most this many [`REFUSAL_CI_PENDING`] refusals in one tick are free
/// (#15972): the step-outcome ledger cools each refused pair for the
/// `ci_pending` cooldown, and the read behind one is conditional, so a repo
/// whose every PR is in CI (the 2026-11-29 gf180-parasynth incident: ~30 of
/// ~44 Judge candidates pending) must not spend the tick's passes on them
/// and end at `pass_limit` with its slots empty — the captain-refusal
/// failure (#12700) in another coat. Its own bound: more than a lost claim's
/// (no claim subprocess), fewer than a captain's (a forge read each).
pub const MAX_FREE_CI_PENDING_PER_TICK: u32 = 64;
/// The spawn refusal when no runtime on this host can serve an independent review:
/// a host constraint, and a cheap pass like a captain refusal (#17336).
pub const REFUSAL_RUNTIME_EXCLUDED: &str = "runtime_excluded";
/// At most this many [`REFUSAL_RUNTIME_EXCLUDED`] refusals in one tick are
/// free (#17336): they spend no pass and no slot draw. The refusal is made
/// before any lock, claim or forge call, so, like a captain refusal, its bound
/// is larger than a lost claim's. When every non-Claude runtime is out of
/// quota the 2026-12-09 incident saw ~80 such PRs per host sit at the top of
/// the draw; a bound above that reaches the Claude-eligible work behind them,
/// and draws stay without replacement, so the tick still ends when its pool
/// drains.
pub const MAX_FREE_RUNTIME_EXCLUDED_PER_TICK: u32 = 128;
/// The reason a second Champion merge in one repo is held back (design §6):
/// the queue row's detail. Since #12494 it is not a pass: the item leaves the
/// pool before the draw ([`exclude_claimed`], [`ItemDraw::close_steps`]).
pub const PASS_MERGE: &str = "merge_in_flight";
/// The spawn hold of the shared GitHub rate-limit breaker (#12298): the
/// spawner's `held()` while the breaker is open, the held rows' `detail` and
/// the tick span's `loom.dispatch.spawn_hold`.
pub const HOLD_RATE_LIMIT_BREAKER: &str = "rate_limit_breaker";
/// The spawn hold of the host's shared budget (#17548): the spawner's
/// `held()` once the budget is full, the reason of a spawn whose slot a role
/// run took between the tick's count and its claim, the held rows' `detail`
/// and the tick span's `loom.dispatch.spawn_hold`.
pub const HOLD_HOST_BUDGET: &str = "host_budget";

/// The spawn hold of the disk admission floor (#18036): a hold that engaged
/// after the tick read its halt causes.
pub const HOLD_DISK_FLOOR: &str = "disk_floor";

/// The [`CapacityWait`] a spawn hold names (#17721): the breaker's is a rate
/// limit, the ended wait on the spawns ([`HOLD_SPAWN_WAIT`]) a `spawn_wait`,
/// the shared budget's a full cap (a role run or a newer step holds the
/// slot). A hold this does not know is logged and counted as a stopped draw,
/// never as a rate limit.
fn wait_of_hold(hold: &str) -> CapacityWait {
    match hold {
        HOLD_RATE_LIMIT_BREAKER => CapacityWait::RateLimited,
        HOLD_SPAWN_WAIT => CapacityWait::SpawnWait,
        HOLD_HOST_BUDGET => CapacityWait::Slots,
        HOLD_DISK_FLOOR => CapacityWait::DrawStopped,
        other => {
            log::error!("work_finder: unclassified spawn hold {other:?}");
            CapacityWait::DrawStopped
        }
    }
}

/// A host hold can engage during a spawn, after the pre-batch check.
fn note_spawn_hold(report: &mut TickReport, key: &PriorityCandidate, hold: &str) {
    resolve(&mut report.queue, key, Qd::DeferredCapacity, Some(hold.to_string()));
    report.defer(wait_of_hold(hold));
    report.spawn_hold = Some(hold.to_string());
}

/// The steps serialised behind a repo's Champion merge (design §6).
///
/// `ChampionHoldReevaluate` stays in (#12494 asked whether it must): it is
/// not a lighter step. It spawns the same [`StepRole::ChampionMerge`] role on
/// an approved PR under a Champion hold, and when the hold no longer applies
/// that run merges the PR. Letting it run beside another merge in the repo
/// would be two merges in flight. It is also what the registry's own-merge
/// check ([`DrawClaims::merge_in_flight`]) and the peer merge advertisement
/// key on (the role, not the classifier step), so exempting it here alone
/// would leave the two halves of the rule disagreeing.
///
/// `ChampionTriage` (#12499) is out: it never merges (an unlabelled PR has no
/// `loom:pr`), so a merge in flight does not hold it back. It runs as the
/// same role, so while it runs the registry's own-merge check holds the
/// repo's merges back, as a hold re-evaluation does: a short step, accepted
/// over a seventh step role.
pub const MERGE_STEPS: [crate::work_finder::step_item::Step; 2] = [
    crate::work_finder::step_item::Step::ChampionMerge,
    crate::work_finder::step_item::Step::ChampionHoldReevaluate,
];

/// The step is serialised behind its repo's Champion merge ([`MERGE_STEPS`]).
#[must_use]
pub fn is_merge_step(step: crate::work_finder::step_item::Step) -> bool {
    MERGE_STEPS.contains(&step)
}
/// The spawn refusal of a pre-claim that could not be verified
/// (`sweep_registry::step_spawn::lease`): it ends the owner's draws for the
/// tick (module docs, #12260).
pub const REFUSAL_CLAIM_UNVERIFIED: &str = "claim_unverified";
/// The spawn refusal of a confirmed writer rate limit
/// (`sweep_registry::step_spawn::lease`, #13746): the owner's writer
/// installation is exhausted until a confirmed reset, so like
/// [`REFUSAL_CLAIM_UNVERIFIED`] every other draw of the same owner fails the
/// same way — the owner's workspaces leave the draw for the rest of the tick,
/// and the route hold armed from the handoff keeps the owner out of the next
/// ticks' pools until its reset.
pub const REFUSAL_WRITER_LIMITED: &str = crate::writer_limit::OUTCOME;
/// The spawn refusal of a lease comment GitHub refused as content creation
/// (`sweep_registry::step_spawn`, #17575): the block is the writer
/// identity's, not this route's, so every workspace leaves the draw for the
/// rest of the tick, and the refusal told the captain, which holds the fleet.
pub const REFUSAL_CONTENT_BLOCKED: &str = crate::writer_limit::CONTENT_BLOCK_OUTCOME;
/// The fleet-dispatch server's refusal while its fleet-wide hold on
/// content-creating writes stands (#17575): a cheap pass like
/// [`REFUSAL_CAPTAIN_HELD`] (no forge call ran), and every later claim this
/// tick would be refused the same way, so the draw ends.
pub const REFUSAL_CAPTAIN_WRITE_HELD: &str = "captain_write_held";
/// The fleet-dispatch server's refusal while the writer identity's
/// content-creation budget has no permit for the claim's lease comment
/// (#17578): a cheap pass like [`REFUSAL_CAPTAIN_WRITE_HELD`], and the
/// budget is the identity's, so every later claim this tick would be
/// refused the same way and the draw ends.
pub const REFUSAL_CAPTAIN_WRITE_QUEUED: &str = "captain_write_queued";
/// The spawn refusal of a claim a peer won first: a cheap pass (module docs,
/// #12410).
pub const REFUSAL_CLAIM_LOST: &str = "claim_lost";
/// The fleet-dispatch server's refusal of an item another host holds
/// (#12450): a cheap pass like [`REFUSAL_CLAIM_LOST`], and no forge call ran.
pub const REFUSAL_CAPTAIN_HELD: &str = "captain_held";
/// The fleet-dispatch server's refusal of an item under the no-progress
/// hold (#12541, #12581): a cheap pass like [`REFUSAL_CAPTAIN_HELD`] (#12700).
pub const REFUSAL_CAPTAIN_COOLDOWN: &str = "captain_cooldown";
/// The fleet-dispatch server's refusal of an item whose inputs are unchanged
/// since the last no-progress run of its kind (#16722): a hold like
/// [`REFUSAL_CAPTAIN_COOLDOWN`], decided by input instead of by time alone.
pub const REFUSAL_SKIPPED_UNCHANGED: &str = "skipped_unchanged";
/// A captain does not consider this worker eligible for the requested role.
pub const REFUSAL_CAPTAIN_NOT_ELIGIBLE: &str = "captain_not_eligible";
/// The fleet-dispatch server's refusal of a host at its cap (#12450): every
/// later claim this tick would be refused the same way, so the draw ends.
/// The captain no longer sends it (#12864); kept for an older captain in a
/// mixed-version fleet.
pub const REFUSAL_CAPTAIN_CAP: &str = "captain_cap";

/// Why a tick's draw loop stopped (#12410): the tick span's
/// `loom.dispatch.stop`, a closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TickStop {
    /// Every free slot was filled.
    #[default]
    Filled,
    /// No slot was free.
    NoSlots,
    /// The pool had nothing left to draw.
    PoolDrained,
    /// The tick spent its [`MAX_PASSES_PER_TICK`] passes.
    PassLimit,
    /// Every open slot gave up after [`MAX_DRAWS_PER_SLOT`] draws.
    SlotDraws,
    /// The spawner held the spawns (the shared rate-limit breaker, #12298).
    SpawnHold,
    /// The fleet-dispatch captain refused a claim with `cap` (#12450): this
    /// host is at its fleet cap, so every repo left the draw. Without its own
    /// stop the tick would read `pool_drained`, which it was not. Only an
    /// older captain sends `cap`; since #12864 the captain never does.
    CaptainCap,
    /// The pool's total weight overflowed ([`DrawError::WeightOverflow`]).
    WeightOverflow,
}

impl TickStop {
    /// The attribute value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Filled => "filled",
            Self::NoSlots => "no_slots",
            Self::PoolDrained => "pool_drained",
            Self::PassLimit => "pass_limit",
            Self::SlotDraws => "slot_draws",
            Self::SpawnHold => "spawn_hold",
            Self::CaptainCap => "captain_cap",
            Self::WeightOverflow => "weight_overflow",
        }
    }
}

/// The forge owner of a workspace's `owner/repo` slug, lowercased (GitHub
/// owners are case-insensitive). Pure.
#[must_use]
pub fn forge_owner(repo: &str) -> String {
    repo.split_once('/')
        .map_or(repo, |(owner, _)| owner)
        .to_ascii_lowercase()
}

/// Close every still-open workspace of `owner` out of the tick's draw and
/// resolve its queue rows as waiting on `reason` (#12260's close for
/// `claim_unverified`; #13746 adds it for a confirmed writer rate limit):
/// the first refusal suppresses the route's later requests this tick, while
/// what already runs finishes normally. Returns the rows it resolved.
fn close_owner(
    workspaces: &[StepWorkspace],
    draw: &mut ItemDraw,
    rows: &mut [TickQueueRow],
    owner: &str,
    reason: &str,
) -> usize {
    let mut resolved = 0usize;
    let held: Vec<usize> = workspaces
        .iter()
        .filter(|w| forge_owner(&w.repo) == owner)
        .map(|w| w.idx)
        .collect();
    for idx in &held {
        draw.close_repo(*idx);
    }
    for row in rows.iter_mut().filter(|r| r.disposition.is_none()) {
        if held.contains(&row.key.workspace_idx) {
            row.disposition = Some(Qd::DeferredCapacity);
            row.detail = Some(reason.to_string());
            resolved += 1;
        }
    }
    resolved
}

/// [`close_owner`] for every workspace at once: the reason is the fleet's,
/// not one owner's (#17575: GitHub blocked content creation, or the captain
/// holds the fleet for it), so the rest of the tick draws nothing.
fn close_fleet(
    workspaces: &[StepWorkspace],
    draw: &mut ItemDraw,
    rows: &mut [TickQueueRow],
    reason: &str,
) -> usize {
    let mut resolved = 0usize;
    for w in workspaces {
        draw.close_repo(w.idx);
    }
    for row in rows.iter_mut().filter(|r| r.disposition.is_none()) {
        row.disposition = Some(Qd::DeferredCapacity);
        row.detail = Some(reason.to_string());
        resolved += 1;
    }
    resolved
}

static TICK_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The next value of this process's tick counter, the `loom-draw/v3` seed's
/// third input.
#[must_use]
pub fn next_tick_counter() -> u64 {
    TICK_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// One workspace as the tick draws from it.
#[derive(Debug, Clone)]
pub struct StepWorkspace {
    /// Its index among the tick's roots.
    pub idx: usize,
    /// The forge slug: the `repo` `pick.decision` names.
    pub repo: String,
    /// Its roster weight `w_repo` (0: never drawn).
    pub weight: u32,
    /// `in_flight_repo`: its items this host runs or a peer advertises a
    /// live claim on, counted before the draw takes them out of the pool.
    pub in_flight: usize,
    /// Its items, weighed.
    pub weighing: Weighing,
    /// A hold keeps it out of the tick (red main, drain, preflight, ...).
    pub halted: bool,
    /// Creation times by target number, for the queue rows' age key.
    pub created_at: HashMap<u32, String>,
    /// Champion merges the repo may still start this tick (#13026): its
    /// `champion.mergeConcurrencyPerRepo` less the merges already in flight.
    /// `1` is the serial lane; the tick closes the repo's merge steps when
    /// it has spawned this many.
    pub merge_slots: usize,
    /// `champion.mergeConcurrencyPerRepo` as resolved for the tick, for the
    /// span (`loom.champion.merge_concurrency`).
    pub merge_concurrency: usize,
    /// The repo's eligible `champion_merge` steps in the tick's pool (#13367),
    /// for the span (`loom.champion.merge_eligible`).
    pub merge_eligible: usize,
    /// Merges in flight in the repo before the tick drew (this host's and
    /// the peers'), for the span.
    pub merges_in_flight: usize,
    /// The workspace writer route's confirmed-exhaustion hold (#13746),
    /// resolved by the driver before the tick: candidates that need the
    /// writer wait instead of drawing and being refused. `None` while the
    /// route is usable or unknown.
    pub writer_hold: Option<WriterHold>,
    /// A spawn an earlier tick stopped waiting for still runs here (#14560):
    /// the workspace waits, so it never has two at once.
    pub spawn_pending: bool,
    /// Why the workspace is held (#9017, #17750): the token a halted
    /// workspace's rows carry in their `detail`. `None` when nothing holds it.
    pub halt_cause: Option<HaltCause>,
    /// The same-tick file-overlap gate's view of the repo (#9781, #17750):
    /// each drawable item's `## Affected Files` paths, and the surface this
    /// host's live claims there occupy.
    pub surfaces: crate::work_finder::affected_files::Surfaces,
}

impl StepWorkspace {
    /// The paths a Builder step on `item` would share with work its repo
    /// already has this tick (#9781): this host's live claims, and the
    /// Builders the tick started here. Empty when it may be spawned:
    /// not a Builder, a verified red-main fix (#9244), an unknown surface, or
    /// nothing in common.
    fn overlap(&self, gate: &OverlapGate, step: Step, item: u32, lane: Lane) -> Vec<String> {
        if step != Step::Builder || lane == Lane::RedMain {
            return Vec::new();
        }
        gate.defer(self.idx, &self.surfaces, item)
    }

    /// Why the workspace's candidates wait before the draw, and until when
    /// if that is known: its queue rows' `detail` and `held_until`, with the
    /// [`CapacityWait`] each is counted as (#17721).
    fn draw_hold(&self) -> Option<(CapacityWait, &str, Option<i64>)> {
        match &self.writer_hold {
            Some(hold) => Some((CapacityWait::RateLimited, &hold.detail, Some(hold.until_epoch))),
            None => self
                .spawn_pending
                .then_some((CapacityWait::SpawnWait, SPAWN_PENDING, None)),
        }
    }
}

/// A workspace's writer route hold (#13746): why its write-needing
/// candidates wait, and when the confirmed reset releases them. The queue
/// rows carry both (`detail`, `held_until`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterHold {
    /// The waiting reason with the UTC reset, e.g.
    /// `writer_rate_limited until 2026-11-19T21:39:45+00:00`.
    pub detail: String,
    /// The reset (epoch seconds): `held_until` on the queue rows.
    pub until_epoch: i64,
}

impl WriterHold {
    /// The hold `writer_limit::hold_note` found at `now`. Pure.
    #[must_use]
    pub fn from_reset(until_epoch: i64, now: i64) -> Option<Self> {
        (until_epoch > now).then(|| {
            let detail = chrono::DateTime::from_timestamp(until_epoch, 0).map_or_else(
                || format!("{} (reset unconfirmed)", crate::writer_limit::OUTCOME),
                |at| {
                    format!(
                        "{} until {}",
                        crate::writer_limit::OUTCOME,
                        at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    )
                },
            );
            Self {
                detail,
                until_epoch,
            }
        })
    }
}

/// The host-wide limits of one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepTickLimits {
    /// `max_concurrent - occupancy`, saturating.
    pub free_slots: usize,
    /// How many spawns, each in a different repo, run at once (#12298,
    /// `autonomous.workFinder.spawnConcurrency`); `1` is the serial tick.
    pub spawn_concurrency: usize,
    /// The host is in fleet-dispatch fallback (#12450): no `claim_lost` is
    /// free (spec #12452 §9.3).
    pub fallback: bool,
}

/// What the item draws are seeded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedBase {
    pub minute: u64,
    pub host: String,
    pub tick_counter: u64,
}

/// What a spawn attempt came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnResult {
    /// The step runs.
    Spawned,
    /// A gate or the claim refused it: a pass, with its closed reason token
    /// (`loom.dispatch.step`'s `loom.dispatch.reason`).
    Refused(String),
    /// Still running when the tick stopped waiting for it (#14560): it settles
    /// on its own thread, and holds its slot and its workspace until then. A
    /// spawner answers this only once its wait has ended, and from then on is
    /// [`StepSpawner::held`], so no later round meets the workspace.
    Pending,
}

/// Spawns one step in workspace `idx`.
pub trait StepSpawner {
    fn spawn(&mut self, idx: usize, request: &StepSpawnRequest) -> SpawnResult;

    /// Spawn one round's steps (#12298), each in a different workspace, and
    /// answer **in `batch` order**. The tick applies the answers in that
    /// order, so a spawner may run them concurrently. The default runs them
    /// one after another.
    /// Whether spawning must stop for the rest of the tick: the shared GitHub
    /// rate-limit breaker tripped since the tick started, so every pre-claim
    /// would be a failed forge call (#12298), or the tick's wait on its spawns
    /// ended (#14560). Asked before each round's batch. The default never
    /// stops.
    fn held(&mut self) -> Option<&'static str> {
        None
    }

    fn spawn_batch(&mut self, batch: &[(usize, StepSpawnRequest)]) -> Vec<SpawnResult> {
        batch
            .iter()
            .map(|(idx, request)| self.spawn(*idx, request))
            .collect()
    }
}

/// One tick's outcome: the report every tick consumer reads, plus the passes
/// by reason.
#[derive(Debug, Clone, Default)]
pub struct StepTick {
    pub report: TickReport,
    /// Passes by reason (`claimed`, `pool_exhausted`, `merge_in_flight`, ...).
    pub passes: BTreeMap<String, usize>,
    /// Draws taken, across workspaces.
    pub draws: usize,
    /// The slots the tick could fill: its free slots (#12427 removed every
    /// automatic admission cap).
    pub budget: usize,
    /// Why the draw loop stopped.
    pub stop: TickStop,
    /// Merge steps held back because their repo had a merge in flight
    /// (#12494): before the tick ([`Exclusion::MergeInFlight`]), after a merge
    /// this tick spawned, or drawn before it spawned. The tick span's
    /// `loom.dispatch.merge_deferred`.
    ///
    /// [`Exclusion::MergeInFlight`]: super::item_draw::Exclusion::MergeInFlight
    pub merge_deferred: usize,
    /// The largest `champion.mergeConcurrencyPerRepo` among the tick's
    /// repos (#13026): the span's `loom.champion.merge_concurrency`.
    pub merge_concurrency: usize,
    /// Eligible `champion_merge` steps across the tick's repos (#13367): the
    /// span's `loom.champion.merge_eligible`.
    pub merge_eligible: usize,
    /// Champion merges in flight across the tick's repos once it ended: those
    /// running before it plus those it spawned (#13026).
    pub merges_in_flight: usize,
    /// Draws that never reached the spawner: a merge step drawn in a repo
    /// before the round that spawned the repo's merge applied it, or a
    /// Builder the same-tick file-overlap gate deferred (#9781).
    pub draws_unspawned: usize,
}

/// The inputs a step on `item` sends the captain (#16722): its kind (the
/// step's wire name) and the fingerprint its gather computed. Pure.
#[must_use]
pub fn step_inputs(
    step: crate::work_finder::step_item::Step,
    item: &crate::work_finder::step_item::Item,
) -> Option<crate::fleet_dispatch::table::Inputs> {
    crate::fleet_dispatch::table::Inputs::from_wire(Some(step.as_str()), item.inputs.as_ref())
}

/// The queue disposition a pass reason reads as.
#[must_use]
pub fn disposition_of(reason: &str) -> Qd {
    match reason {
        // #12105: a Doctor standing down on another actor's work
        // (`peer_active`), or a step held by the Judge no-verdict backstop
        // (`backstop_hold`), is someone else's claim, not a dispatch error.
        "claimed"
        | "claim_lost"
        | "peer_active"
        | "backstop_hold"
        | REFUSAL_CAPTAIN_HELD
        | REFUSAL_CAPTAIN_COOLDOWN
        | REFUSAL_SKIPPED_UNCHANGED => Qd::LeaseHeld,
        REFUSAL_CAPTAIN_NOT_ELIGIBLE => Qd::HostConstraint,
        REFUSAL_CAPTAIN_CAP | "captain_grace" | "captain_refused" => Qd::DeferredCapacity,
        // #13746: a writer rate limit is a waiting state, not an error — the
        // route holds until its reset, and the row names it.
        REFUSAL_WRITER_LIMITED => Qd::DeferredCapacity,
        // #17575: GitHub blocked content creation (this host's write), or the
        // captain holds the fleet for it — a wait for the block to lift, on
        // every route at once. So is #17578's budget: a wait for a permit.
        REFUSAL_CAPTAIN_WRITE_HELD | REFUSAL_CAPTAIN_WRITE_QUEUED | REFUSAL_CONTENT_BLOCKED => {
            Qd::DeferredCapacity
        }
        // #15972: CI still running at a Judge step's head is a wait too; the
        // ledger cools the pair and the row names the reason.
        REFUSAL_CI_PENDING => Qd::DeferredCapacity,
        // #17548: the shared budget filled since the tick counted its slots.
        HOLD_HOST_BUDGET => Qd::DeferredCapacity,
        HOLD_DISK_FLOOR => Qd::DeferredCapacity,
        // #16802: a Builder draw escalated to Codex that found no Codex seat
        // waits for headroom; it never falls back to Claude.
        crate::step_dispatch::glm_escalation::WAIT_REASON => Qd::DeferredCapacity,
        // #16588: no session on this host can reach the status broker a
        // Champion merge step's target requires — this host's constraint.
        REFUSAL_BROKER_UNAVAILABLE => Qd::HostConstraint,
        // #16710: nor register a protected merge's revert watch.
        REFUSAL_HOST_CHECKOUT_REQUIRED => Qd::HostConstraint,
        // The installed helper may have changed since the pool was shaped.
        REFUSAL_INSTALL_INCOMPATIBLE => Qd::HostConstraint,
        // #17963: no runtime this host can launch holds the item's declared
        // capability — this host's constraint, not a pool fact: the item is
        // drawn again once a runtime that holds it is free, or another host
        // takes it.
        crate::capability::CAPABILITY_MISSING_REASON => Qd::HostConstraint,
        // #16709: an independent second review refused because this draw
        // admitted a runtime the first approval already used
        // (`runtime_excluded`) waits for another runtime or host, like
        // `runtime_rejected`; it is not a dispatch error.
        "pool_exhausted"
        | "no_token_pool"
        | "token_selection_failed"
        | "runtime_rejected"
        | REFUSAL_RUNTIME_EXCLUDED
        | "model_runtime_mismatch"
        | "admission_refused" => Qd::HostConstraint,
        "roll_paused" => Qd::DeferredCapacity,
        "workspace_commands_missing" | crate::sweep_registry::step_spawn::UNRESOLVED => {
            Qd::WorkspaceCommandsMissing
        }
        crate::sweep_registry::ALREADY_LANDED_REASON => Qd::AlreadyLanded,
        PASS_MERGE => Qd::LeaseHeld,
        _ => Qd::DispatchError,
    }
}

/// `ws`'s drawable pool by step and its exclusions by reason (#12734). A
/// held workspace draws nothing, so its pool is empty. Pure.
fn repo_depth(ws: &StepWorkspace) -> RepoDepth {
    let mut depth = RepoDepth {
        repo: ws.repo.clone(),
        ..RepoDepth::default()
    };
    if !ws.halted {
        for c in &ws.weighing.pool {
            *depth.pool.entry(c.step.as_str()).or_default() += 1;
        }
    }
    for (reason, &n) in &ws.weighing.excluded {
        *depth.excluded.entry(reason.as_str()).or_default() += n;
    }
    depth
}

/// Take out of `w`'s pool every item `claims` names (this host's live runs
/// and the peers' live claims), each a `claimed` pass, and every merge step
/// ([`MERGE_STEPS`]) but the one being merged while this host and the peers
/// have as many merges in flight in this repo as its merge concurrency
/// ([`DrawClaims::merge_limit`], one by default), each a
/// [`Exclusion::MergeInFlight`]
/// (#12494: deferred before the draw, so it costs no draw and no pass).
/// Pure.
///
/// [`Exclusion::MergeInFlight`]: super::item_draw::Exclusion::MergeInFlight
pub fn exclude_claimed(w: &mut Weighing, claims: &DrawClaims) {
    use super::item_draw::{ExcludedItem, Exclusion};
    let mut claimed = 0usize;
    let mut deferred = 0usize;
    let mut taken: Vec<ExcludedItem> = Vec::new();
    w.pool.retain(|c| {
        let target = c.target();
        let exclusion = if claims.items.contains(&target) {
            claimed += 1;
            Exclusion::Pass(PassReason::Claimed)
        } else if is_merge_step(c.step)
            && claims
                .merges_in_flight
                .iter()
                .filter(|(pr, _)| *pr != target)
                .count()
                >= claims.merge_limit()
        {
            deferred += 1;
            Exclusion::MergeInFlight
        } else {
            return true;
        };
        taken.push(ExcludedItem {
            item: c.item.clone(),
            exclusion,
            gate: None,
        });
        false
    });
    w.excluded_items.extend(taken);
    if claimed > 0 {
        *w.excluded
            .entry(Exclusion::Pass(PassReason::Claimed))
            .or_default() += claimed;
    }
    if deferred > 0 {
        *w.excluded.entry(Exclusion::MergeInFlight).or_default() += deferred;
    }
}

/// Take every Builder step out of `w`'s pool, as a `shared_pr` pass: the
/// repo's open-PR listing failed, so a PR linked only by its branch is
/// invisible and a Builder step could duplicate it. Pure.
pub fn exclude_builders(w: &mut Weighing) -> usize {
    w.exclude_where(super::item_draw::Exclusion::Pass(PassReason::SharedPr), |c| {
        c.step == crate::work_finder::step_item::Step::Builder
    })
}

/// The closed-set skip reason a spawn refusal reads as on `pick.decision`.
fn refusal_skip(reason: &str) -> PickSkipReason {
    match disposition_of(reason) {
        Qd::LeaseHeld => PickSkipReason::InFlight,
        Qd::HostConstraint
            if reason == REFUSAL_INSTALL_INCOMPATIBLE
                || reason == crate::capability::CAPABILITY_MISSING_REASON =>
        {
            PickSkipReason::HostConstraint
        }
        Qd::HostConstraint => PickSkipReason::Quota,
        Qd::DeferredCapacity => PickSkipReason::Cap,
        Qd::AlreadyLanded => PickSkipReason::AlreadyLanded,
        _ => PickSkipReason::Error,
    }
}

/// Fold the weight-0 counts onto the tick report's skip counters, so the
/// tick line and the summary keep reading.
fn count_exclusions(report: &mut TickReport, w: &Weighing) {
    use super::item_draw::Exclusion as E;
    for (reason, &n) in &w.excluded {
        let slot = match reason {
            // The tick already reports this workspace's main-red halt.
            E::RedMainOnly => continue,
            E::Pass(PassReason::Claimed | PassReason::Queued) | E::MergeInFlight => {
                &mut report.skipped_in_flight
            }
            E::Pass(PassReason::SharedPr) => &mut report.skipped_pr_open,
            E::Pass(PassReason::CapabilityMissing)
            | E::PoolExhausted
            | E::InstallIncompatible
            | E::HostConstraint => &mut report.skipped_host_constraint,
            E::BuildBackoff => &mut report.deferred_build_backoff,
            E::CoolingDown
            | E::Pass(
                PassReason::CiPending
                | PassReason::BackstopHeld
                | PassReason::HeldAtHead
                | PassReason::AuthorGateHeld
                | PassReason::Conflicting
                | PassReason::Stacked
                | PassReason::OrphanStackMarkersUnknown
                | PassReason::OperatorLinkUnverified
                | PassReason::QueueMembershipUnknown,
            ) => &mut report.skipped_noop_cooldown,
            // #6685: the issue's own `loom:recheck-interval` window.
            E::RecheckInterval => &mut report.skipped_recheck_interval,
            E::Pass(PassReason::HardExclusion) => &mut report.skipped_declined,
            // #15971: a parked review lane is an operator hold, like `Pass(Operator)`.
            E::ReviewLaneParked => &mut report.skipped_labeled,
            E::Pass(
                PassReason::Frozen
                | PassReason::Operator
                | PassReason::Sequenced
                | PassReason::Blocked
                | PassReason::Epic
                | PassReason::Tracker
                | PassReason::TrackingParent
                | PassReason::Digest
                | PassReason::Proposal
                | PassReason::NoStage
                | PassReason::Draft
                | PassReason::HostSkipLabel,
            ) => &mut report.skipped_labeled,
        };
        *slot += n;
    }
}

fn key_of(ws: &StepWorkspace, c: &Candidate) -> PriorityCandidate {
    PriorityCandidate {
        workspace_idx: ws.idx,
        workspace_weight: ws.weight,
        created_at: ws.created_at.get(&c.target()).cloned(),
        number: c.target(),
        level: c.terms.level,
        main_red_fix: c.item.lane == Lane::RedMain,
    }
}

/// A candidate a round will spawn (#12298), in draw order.
struct Pending {
    /// Its open slot's position in the round.
    slot: usize,
    ws_idx: usize,
    key: PriorityCandidate,
    merge: bool,
    request: StepSpawnRequest,
}

/// An item the fleet-dispatch captain offered this host (#12817): spawned
/// first if it is in the gated pool, and never otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The forge slug, as the captain names it.
    pub repo: String,
    pub item: u32,
    pub role: StepRole,
}

/// Run one step tick over `workspaces` (module docs).
pub fn run(
    workspaces: Vec<StepWorkspace>,
    limits: StepTickLimits,
    seed: &SeedBase,
    knobs: &PoolKnobs,
    spawner: &mut dyn StepSpawner,
) -> StepTick {
    run_with_offers(workspaces, limits, seed, knobs, spawner, &[])
}

/// Take from `pool` the item each of `offers` names, up to `limit`, in
/// offer order. An offer whose item is not in the pool (a gate or the
/// classification left it out, or its workspace is held) is not taken, so an
/// offer cannot skip a gate. Pure.
fn take_offered(
    pool: &mut Vec<Candidate>,
    workspaces: &[StepWorkspace],
    offers: &[Offer],
    limit: usize,
) -> Vec<Candidate> {
    let mut taken: Vec<Candidate> = Vec::new();
    for offer in offers {
        if taken.len() >= limit {
            break;
        }
        let in_repo = |c: &Candidate| {
            workspaces
                .iter()
                .any(|w| w.idx == c.workspace_idx && w.repo.eq_ignore_ascii_case(&offer.repo))
        };
        let at = pool.iter().position(|c| {
            c.target() == offer.item && StepRole::from(c.step) == offer.role && in_repo(c)
        });
        if let Some(at) = at {
            taken.push(pool.remove(at));
        }
    }
    taken
}

/// [`run`], spawning first the `offers` that pass the gates (#12817): each
/// is taken from the pool before the draw, spawned through the same spawner
/// as a draw, and counts against the tick's free slots. The rest of the
/// slots draw as before.
pub fn run_with_offers(
    workspaces: Vec<StepWorkspace>,
    limits: StepTickLimits,
    seed: &SeedBase,
    knobs: &PoolKnobs,
    spawner: &mut dyn StepSpawner,
    offers: &[Offer],
) -> StepTick {
    run_with_role_holds(
        workspaces,
        limits,
        seed,
        knobs,
        spawner,
        offers,
        &BTreeSet::new(),
        &mut |_| {},
    )
}

/// As above, also skip worker-held roles in the local draw. A fresh captain
/// offer may still take its candidate through the ordinary gates.
///
/// `on_listed` runs once, before the first spawn, with the report as it
/// stands once every workspace's pool is seeded and the holds known before
/// the draw are applied (#14560): every pooled row is there, the ones no
/// draw has reached yet with no disposition. The spawns are the tick's slow
/// part, so the loop publishes the queue count from that snapshot instead
/// of waiting for the draws.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)] // one loop, kept whole so the pass rules read in order.
pub(crate) fn run_with_role_holds(
    mut workspaces: Vec<StepWorkspace>,
    limits: StepTickLimits,
    seed: &SeedBase,
    knobs: &PoolKnobs,
    spawner: &mut dyn StepSpawner,
    offers: &[Offer],
    local_role_holds: &BTreeSet<&str>,
    on_listed: &mut dyn FnMut(&mut TickReport),
) -> StepTick {
    let mut pass_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut draws_taken = 0usize;
    let mut report = TickReport::default();

    // The pool is every repo's items, repos in workspace order.
    workspaces.sort_by_key(|w| w.idx);
    let mut repos: BTreeMap<usize, RepoTerms> = BTreeMap::new();
    let mut pool: Vec<Candidate> = Vec::new();
    // Merge steps held back by a repo's merge in flight (#12494).
    let mut merge_deferred = 0usize;
    let mut draws_unspawned = 0usize;
    // Those a merge this tick spawned took out of the pool, by repo.
    let mut deferred: BTreeMap<usize, usize> = BTreeMap::new();
    for ws in &workspaces {
        count_exclusions(&mut report, &ws.weighing);
        merge_deferred += ws
            .weighing
            .excluded
            .get(&super::item_draw::Exclusion::MergeInFlight)
            .copied()
            .unwrap_or(0);
        report.seen += ws.weighing.pool.len() + ws.weighing.excluded.values().sum::<usize>();
        report.depth.push(repo_depth(ws));
        report
            .vi_demotions
            .extend(ws.weighing.demotions.iter().cloned());
        // A held workspace contributes no candidates to the draw (before the
        // captain's offers are taken, too), so its writer route is never
        // asked to write this tick (#13746).
        if !ws.halted && ws.draw_hold().is_none() {
            repos.insert(
                ws.idx,
                RepoTerms {
                    weight: ws.weight,
                    in_flight: ws.in_flight,
                },
            );
            pool.extend(ws.weighing.pool.iter().cloned());
        }
    }
    let by_idx: BTreeMap<usize, &StepWorkspace> = workspaces.iter().map(|w| (w.idx, w)).collect();
    let offered = take_offered(&mut pool, &workspaces, offers, limits.free_slots);
    // Rows are built once the offers are taken, so each is classified once.
    for ws in &workspaces {
        for c in &ws.weighing.pool {
            let row = |disposition, detail: Option<&str>, held_until| TickQueueRow {
                key: key_of(ws, c),
                disposition,
                detail: detail.map(str::to_string),
                updated_at: None,
                held_until,
                story_points: c.item.story_points,
                step: Some(c.step),
            };
            // A repo of roster weight 0 is off, not waiting: no capacity
            // would draw its rows, so no hold charges them a wait. Only a
            // captain's offer, which is not a draw, takes one. A halted
            // repo keeps its own cause.
            if ws.weight == 0
                && !ws.halted
                && !offered
                    .iter()
                    .any(|o| o.workspace_idx == ws.idx && o.target() == c.target())
            {
                let cause = HaltCause::WeightZero.as_str();
                report
                    .queue
                    .push(row(Some(Qd::WorkspaceHalted), Some(cause), None));
                continue;
            }
            // #13746: a workspace whose writer route is confirmed exhausted
            // waits before the draw — no draw, no spawn, no refusal span.
            // Its row names the reason and the reset instead.
            // A workspace whose earlier spawn still runs waits the same way.
            if let Some((wait, detail, until)) = ws.draw_hold() {
                let until = until.and_then(|at| chrono::DateTime::from_timestamp(at, 0));
                report
                    .queue
                    .push(row(Some(Qd::DeferredCapacity), Some(detail), until));
                report.defer(wait);
                continue;
            }
            // #9017: a held workspace's row names which hold tripped.
            report.queue.push(row(
                ws.halted.then_some(Qd::WorkspaceHalted),
                ws.halt_cause.filter(|_| ws.halted).map(HaltCause::as_str),
                None,
            ));
        }
    }
    if !limits.fallback && !local_role_holds.is_empty() {
        let mut held_rows = BTreeSet::new();
        pool.retain(|c| {
            let held = local_role_holds.contains(StepRole::from(c.step).role_name());
            if held {
                held_rows.insert((c.workspace_idx, c.target()));
            }
            !held
        });
        for row in &mut report.queue {
            if row.disposition.is_none()
                && held_rows.contains(&(row.key.workspace_idx, row.key.number))
            {
                row.disposition = Some(Qd::HostConstraint);
                row.detail = Some(REFUSAL_CAPTAIN_NOT_ELIGIBLE.to_string());
                report.skipped_host_constraint += 1;
            }
        }
    }
    // #14560: the count is known here; the draws below only spend time.
    on_listed(&mut report);
    let mut draw = ItemDraw::new(
        pool,
        repos,
        *knobs,
        SeedKey {
            minute: seed.minute,
            host: seed.host.clone(),
            tick_counter: seed.tick_counter,
        },
    );
    let mut draws: Vec<DrawRecord> = Vec::new();
    // Champion merges spawned in the repo this tick (#13026); the repo's
    // merge steps close once they reach its `merge_slots`.
    let mut merging: BTreeMap<usize, usize> = BTreeMap::new();
    // Draws the spawn or the merge rule refused, by repo and reason.
    let mut refused: BTreeMap<usize, BTreeMap<String, usize>> = BTreeMap::new();
    // The same-tick file-overlap gate (#9781): the surface the Builders this
    // tick started occupy, and how many draws it deferred, by repo.
    let mut overlap = OverlapGate::default();
    let mut overlaps: BTreeMap<usize, usize> = BTreeMap::new();
    let mut overflow = false;

    let mut passes = 0u32;
    let mut order: Vec<(usize, u32)> = Vec::new();
    let mut exhausted = false;
    // The captain's offers that passed the gates spawn first, one at a time,
    // and hold their slots (#12817). A refusal is counted like a draw's but
    // spends none of the tick's passes: it was not a draw.
    let mut offered_spawned = 0usize;
    // Attempts still running at the end of the tick: each keeps its slot.
    let mut pending = 0usize;
    for c in &offered {
        let idx = c.workspace_idx;
        let Some(&ws) = by_idx.get(&idx) else {
            continue;
        };
        let key = key_of(ws, c);
        order.push((idx, key.number));
        let merge = is_merge_step(c.step);
        if merge && merging.get(&idx).copied().unwrap_or(0) >= ws.merge_slots {
            merge_deferred += 1;
            resolve(&mut report.queue, &key, Qd::LeaseHeld, Some(PASS_MERGE.to_string()));
            continue;
        }
        let shared = ws.overlap(&overlap, c.step, key.number, c.item.lane);
        if !shared.is_empty() {
            resolve(&mut report.queue, &key, Qd::DeferredFileOverlap, Some(defer_detail(&shared)));
            *overlaps.entry(idx).or_default() += 1;
            continue;
        }
        if let Some(hold) = spawner.held() {
            report.spawn_hold = Some(hold.to_string());
            resolve(&mut report.queue, &key, Qd::DeferredCapacity, Some(hold.to_string()));
            report.defer(wait_of_hold(hold));
            break;
        }
        let request = StepSpawnRequest {
            item: key.number,
            role: StepRole::from(c.step),
            queue_step: Some(c.step),
            draw_attempt: 1,
            age_source: c.terms.age_source.as_str().to_string(),
            resumed: false,
            draw: None,
            story_points: c.item.story_points,
            hold_auth: c.item.hold_auth.clone(),
            hold_observation: c.item.hold_observation,
            inputs: step_inputs(c.step, &c.item),
            exclude_runtimes: c
                .item
                .second_review
                .as_ref()
                .map(|r| r.exclude_runtimes.clone())
                .unwrap_or_default(),
            cycle_grant: c.item.cycle_grant.clone(),
            host_checkout: c.item.host_checkout,
            linked_issue: c.item.closes_issue,
            required_capabilities: c.item.required_capabilities.clone(),
        };
        match spawner.spawn(idx, &request) {
            SpawnResult::Spawned => {
                if merge {
                    let spawned = merging.entry(idx).or_default();
                    *spawned += 1;
                    let closed = if *spawned >= ws.merge_slots {
                        draw.close_steps(idx, &MERGE_STEPS)
                    } else {
                        Vec::new()
                    };
                    for other in closed {
                        // A row already decided (a weight-0 repo's) is not
                        // one the merge gate defers.
                        if resolve(
                            &mut report.queue,
                            &key_of(ws, &other),
                            Qd::LeaseHeld,
                            Some(PASS_MERGE.to_string()),
                        ) {
                            merge_deferred += 1;
                            *deferred.entry(idx).or_default() += 1;
                        }
                    }
                }
                overlap.occupy(idx, &ws.surfaces, key.number);
                resolve(&mut report.queue, &key, Qd::Dispatched, None);
                report.dispatched += 1;
                offered_spawned += 1;
            }
            SpawnResult::Pending => {
                overlap.occupy(idx, &ws.surfaces, key.number);
                note_pending(&mut report, &key);
                offered_spawned += 1;
                pending += 1;
            }
            SpawnResult::Refused(reason) => {
                if matches!(reason.as_str(), HOLD_HOST_BUDGET | HOLD_DISK_FLOOR) {
                    note_spawn_hold(&mut report, &key, &reason);
                    break;
                }
                let disposition = disposition_of(&reason);
                if disposition == Qd::DispatchError {
                    report.errors += 1;
                }
                resolve(&mut report.queue, &key, disposition, Some(reason.clone()));
                *refused
                    .entry(idx)
                    .or_default()
                    .entry(reason.clone())
                    .or_default() += 1;
                if reason == REFUSAL_CLAIM_UNVERIFIED {
                    let owner = forge_owner(&ws.repo);
                    for other in workspaces.iter() {
                        if forge_owner(&other.repo) == owner {
                            draw.close_repo(other.idx);
                        }
                    }
                }
                if reason == REFUSAL_WRITER_LIMITED {
                    let owner = forge_owner(&ws.repo);
                    // The refused row is a pass; the owner's other open rows
                    // are the rate limit's waits (#13746, #17721).
                    let closed =
                        close_owner(&workspaces, &mut draw, &mut report.queue, &owner, &reason);
                    report.defer_by(CapacityWait::RateLimited, closed);
                }
                if reason == REFUSAL_CONTENT_BLOCKED
                    || reason == REFUSAL_CAPTAIN_WRITE_HELD
                    || reason == REFUSAL_CAPTAIN_WRITE_QUEUED
                {
                    // #17575: the block is the fleet's; nothing else may
                    // ask the captain for a lease comment this tick.
                    let closed = close_fleet(&workspaces, &mut draw, &mut report.queue, &reason);
                    report.defer_by(CapacityWait::WriteHeld, closed);
                }
                *pass_counts.entry(reason).or_default() += 1;
            }
        }
    }
    let budget = limits.free_slots.saturating_sub(offered_spawned);
    // #12298: slots are filled in rounds. Each round draws one candidate
    // for up to `spawn_concurrency` open slots, never two in one repo, and
    // spawns them as one batch; the results are applied in draw order. A
    // refused slot stays open for the next round. With a concurrency of 1
    // every round is one draw and one spawn, which is the serial tick
    // exactly.
    //
    // The draws are the pool's draws in order, whatever the batching: a
    // draw that lands in a repo the round already holds is not put back
    // (that would change the pool, and its replay) but carried to the
    // head of the next round.
    let concurrency = limits.spawn_concurrency.max(1);
    // Each open slot's draws and, of those, the free ones (`claim_lost`,
    // captain, running-CI and excluded-runtime refusals), in the order the
    // slots opened.
    let mut open: Vec<(u32, u32)> = Vec::new();
    let mut free_losses = 0u32;
    let mut free_captain = 0u32;
    let mut free_ci_pending = 0u32;
    let mut free_runtime_excluded = 0u32;
    let mut captain_capped = false;
    let mut gave_up = 0usize;
    let mut opened = 0usize;
    let mut carry: Option<DrawRecord> = None;
    loop {
        while open.len() < concurrency && opened < budget {
            open.push((0, 0));
            opened += 1;
        }
        if report.spawn_hold.is_some() || open.is_empty() || passes >= MAX_PASSES_PER_TICK {
            break;
        }
        let mut batch: Vec<Pending> = Vec::new();
        let mut done: BTreeSet<usize> = BTreeSet::new();
        'slots: for (slot, (attempts, free)) in open.iter_mut().enumerate() {
            loop {
                if passes >= MAX_PASSES_PER_TICK {
                    break 'slots;
                }
                // A free refusal does not count toward the slot's draws.
                if attempts.saturating_sub(*free) >= MAX_DRAWS_PER_SLOT {
                    done.insert(slot);
                    gave_up += 1;
                    break;
                }
                let record = match carry.take() {
                    Some(record) => record,
                    None => match draw.try_next() {
                        Ok(Some(record)) => record,
                        Ok(None) => {
                            // The tick is exhausted when the round is empty,
                            // else the slot waits for the next round.
                            exhausted = batch.is_empty();
                            break 'slots;
                        }
                        Err(DrawError::WeightOverflow) => {
                            log::error!(
                                "work_finder: item draw stopped — {} ({} items pooled)",
                                DrawError::WeightOverflow,
                                draw.remaining().len()
                            );
                            overflow = true;
                            exhausted = batch.is_empty();
                            break 'slots;
                        }
                    },
                };
                let idx = record.picked.workspace_idx;
                if batch.iter().any(|p| p.ws_idx == idx) {
                    carry = Some(record);
                    break 'slots;
                }
                let Some(&ws) = by_idx.get(&idx) else {
                    exhausted = batch.is_empty();
                    break 'slots;
                };
                let key = key_of(ws, &record.picked);
                order.push((idx, key.number));
                let picked = record.picked.clone();
                let terms = record.terms;
                draws.push(record);
                draws_taken += 1;
                // One Champion merge per repo at a time (design §6). A merge
                // this tick spawned took the repo's other merge steps out of
                // the pool (#12494), so the only one left to meet here is one
                // drawn before that round applied its spawn and carried into
                // this one. It was already drawn, but it is deferred like
                // the rest: no pass and none of the slot's draws.
                let merge = is_merge_step(picked.step);
                if merge && merging.get(&idx).copied().unwrap_or(0) >= ws.merge_slots {
                    merge_deferred += 1;
                    draws_unspawned += 1;
                    resolve(&mut report.queue, &key, Qd::LeaseHeld, Some(PASS_MERGE.to_string()));
                    *deferred.entry(idx).or_default() += 1;
                    continue;
                }
                // #9781: checked once drawn, so a deferral only ever names a
                // candidate the tick would have spawned. Not a pass, and
                // none of the slot's draws: the slot draws again.
                let shared = ws.overlap(&overlap, picked.step, key.number, picked.item.lane);
                if !shared.is_empty() {
                    draws_unspawned += 1;
                    resolve(
                        &mut report.queue,
                        &key,
                        Qd::DeferredFileOverlap,
                        Some(defer_detail(&shared)),
                    );
                    *overlaps.entry(idx).or_default() += 1;
                    continue;
                }
                *attempts += 1;
                batch.push(Pending {
                    slot,
                    ws_idx: idx,
                    merge,
                    request: StepSpawnRequest {
                        item: key.number,
                        role: StepRole::from(picked.step),
                        queue_step: Some(picked.step),
                        draw_attempt: *attempts,
                        age_source: picked.terms.age_source.as_str().to_string(),
                        resumed: false,
                        draw: Some(StepDrawTerms {
                            weight: terms.weight,
                            total_weight: terms.total_weight,
                            repo_items: terms.repo.items,
                            in_flight_repo: terms.repo.in_flight,
                        }),
                        story_points: picked.item.story_points,
                        hold_auth: picked.item.hold_auth.clone(),
                        hold_observation: picked.item.hold_observation,
                        inputs: step_inputs(picked.step, &picked.item),
                        exclude_runtimes: picked
                            .item
                            .second_review
                            .as_ref()
                            .map(|r| r.exclude_runtimes.clone())
                            .unwrap_or_default(),
                        cycle_grant: picked.item.cycle_grant.clone(),
                        host_checkout: picked.item.host_checkout,
                        linked_issue: picked.item.closes_issue,
                        required_capabilities: picked.item.required_capabilities.clone(),
                    },
                    key,
                });
                break;
            }
        }
        if batch.is_empty() && exhausted {
            break;
        }
        let requests: Vec<(usize, StepSpawnRequest)> = batch
            .iter()
            .map(|p| (p.ws_idx, p.request.clone()))
            .collect();
        // A breaker that tripped mid-tick ends the spawns (#12298): the
        // drawn candidates wait for a later tick, named by the hold, and
        // no further round runs. Checked per round, so concurrent spawns
        // cannot burst failed calls into an exhausted budget.
        if !requests.is_empty() {
            if let Some(hold) = spawner.held() {
                log::info!(
                    "work_finder: step spawns stopped for this tick — {hold}; {} drawn \
                     candidate(s) wait",
                    batch.len()
                );
                for p in &batch {
                    resolve(
                        &mut report.queue,
                        &p.key,
                        Qd::DeferredCapacity,
                        Some(hold.to_string()),
                    );
                    report.defer(wait_of_hold(hold));
                }
                report.spawn_hold = Some(hold.to_string());
                break;
            }
        }
        let results = if requests.is_empty() {
            Vec::new()
        } else {
            spawner.spawn_batch(&requests)
        };
        // Apply in draw order, whatever order the spawns finished in. A
        // spawner that answered short refused the rest.
        let results = results
            .into_iter()
            .chain(std::iter::repeat_with(|| SpawnResult::Refused("spawn_failed".to_string())));
        for (p, result) in batch.into_iter().zip(results) {
            let key = p.key;
            let idx = p.ws_idx;
            match result {
                SpawnResult::Spawned => {
                    if let Some(ws) = by_idx.get(&idx) {
                        overlap.occupy(idx, &ws.surfaces, key.number);
                    }
                    if p.merge {
                        let spawned = merging.entry(idx).or_default();
                        *spawned += 1;
                        let full = by_idx.get(&idx).is_none_or(|ws| *spawned >= ws.merge_slots);
                        // The repo's other merge steps leave the pool once
                        // its merge slots are full (#12494, #13026): drawn,
                        // each would only be held back.
                        let closed = if full {
                            draw.close_steps(idx, &MERGE_STEPS)
                        } else {
                            Vec::new()
                        };
                        for c in closed {
                            if let Some(&ws) = by_idx.get(&idx) {
                                resolve(
                                    &mut report.queue,
                                    &key_of(ws, &c),
                                    Qd::LeaseHeld,
                                    Some(PASS_MERGE.to_string()),
                                );
                            }
                            merge_deferred += 1;
                            *deferred.entry(idx).or_default() += 1;
                        }
                    }
                    resolve(&mut report.queue, &key, Qd::Dispatched, None);
                    report.dispatched += 1;
                    done.insert(p.slot);
                }
                // The slot is taken: the attempt may yet spawn into it.
                SpawnResult::Pending => {
                    if let Some(ws) = by_idx.get(&idx) {
                        overlap.occupy(idx, &ws.surfaces, key.number);
                    }
                    note_pending(&mut report, &key);
                    done.insert(p.slot);
                    pending += 1;
                }
                SpawnResult::Refused(reason) => {
                    // A role took the last slot or disk admission closed
                    // between the batch check and the launch.
                    if matches!(reason.as_str(), HOLD_HOST_BUDGET | HOLD_DISK_FLOOR) {
                        note_spawn_hold(&mut report, &key, &reason);
                        done.insert(p.slot);
                        continue;
                    }
                    let disposition = disposition_of(&reason);
                    if disposition == Qd::DispatchError {
                        report.errors += 1;
                    }
                    resolve(&mut report.queue, &key, disposition, Some(reason.clone()));
                    // A lost claim is cheap (module docs, #12410): the item
                    // already left the pool and the slot redraws next round
                    // without spending a pass or one of its draws.
                    // In fleet-dispatch fallback no loss is free (#12450).
                    // A captain refusal is cheaper still (#12700): no forge
                    // call, so it has its own, larger bound. A running-CI
                    // refusal (#15972) has its own too.
                    let captain = matches!(
                        reason.as_str(),
                        REFUSAL_CAPTAIN_HELD
                            | REFUSAL_CAPTAIN_COOLDOWN
                            | REFUSAL_SKIPPED_UNCHANGED
                            | REFUSAL_CAPTAIN_NOT_ELIGIBLE
                            | REFUSAL_CAPTAIN_WRITE_HELD
                            | REFUSAL_CAPTAIN_WRITE_QUEUED
                    );
                    let ci_pending = reason == REFUSAL_CI_PENDING;
                    // An excluded-runtime refusal (#17336) has its own too.
                    let runtime_excluded = reason == REFUSAL_RUNTIME_EXCLUDED;
                    let (spent, bound) = if captain {
                        (&mut free_captain, MAX_FREE_CAPTAIN_REFUSALS_PER_TICK)
                    } else if ci_pending {
                        (&mut free_ci_pending, MAX_FREE_CI_PENDING_PER_TICK)
                    } else if runtime_excluded {
                        (&mut free_runtime_excluded, MAX_FREE_RUNTIME_EXCLUDED_PER_TICK)
                    } else {
                        (&mut free_losses, MAX_FREE_CLAIM_LOST_PER_TICK)
                    };
                    let free_pass = !limits.fallback
                        && (captain
                            || ci_pending
                            || runtime_excluded
                            || reason == REFUSAL_CLAIM_LOST)
                        && *spent < bound;
                    if free_pass {
                        *spent += 1;
                        if let Some((_, free)) = open.get_mut(p.slot) {
                            *free += 1;
                        }
                    } else {
                        passes += 1;
                    }
                    *refused
                        .entry(idx)
                        .or_default()
                        .entry(reason.clone())
                        .or_default() += 1;
                    if reason == REFUSAL_CLAIM_UNVERIFIED {
                        // The owner's writer installation cannot verify a
                        // claim: every workspace of that owner leaves the
                        // draw for the rest of the tick (#12260).
                        let owner = match by_idx.get(&idx) {
                            Some(ws) => forge_owner(&ws.repo),
                            None => String::new(),
                        };
                        for other in workspaces.iter() {
                            if forge_owner(&other.repo) == owner {
                                draw.close_repo(other.idx);
                            }
                        }
                    }
                    if reason == REFUSAL_WRITER_LIMITED {
                        // The writer is exhausted until a confirmed reset:
                        // suppress this route's later requests this tick,
                        // and name the wait on the closed rows (#13746).
                        let owner = match by_idx.get(&idx) {
                            Some(ws) => forge_owner(&ws.repo),
                            None => String::new(),
                        };
                        let closed =
                            close_owner(&workspaces, &mut draw, &mut report.queue, &owner, &reason);
                        report.defer_by(CapacityWait::RateLimited, closed);
                    }
                    if reason == REFUSAL_CONTENT_BLOCKED
                        || reason == REFUSAL_CAPTAIN_WRITE_HELD
                        || reason == REFUSAL_CAPTAIN_WRITE_QUEUED
                    {
                        // #17575: GitHub blocked content creation, or the
                        // captain holds the fleet for it: every repo leaves
                        // the draw for the rest of the tick, and the rows
                        // name the wait.
                        let closed =
                            close_fleet(&workspaces, &mut draw, &mut report.queue, &reason);
                        report.defer_by(CapacityWait::WriteHeld, closed);
                    }
                    if reason == REFUSAL_CAPTAIN_CAP {
                        // The captain holds this host at its cap: every repo
                        // leaves the draw for the rest of the tick (#12450).
                        captain_capped = true;
                        for other in workspaces.iter() {
                            draw.close_repo(other.idx);
                        }
                    }
                    *pass_counts.entry(reason).or_default() += 1;
                }
            }
        }
        // Filled and given-up slots close; the rest draw again.
        let mut slot = 0usize;
        open.retain(|_| {
            let keep = !done.contains(&slot);
            slot += 1;
            keep
        });
        if exhausted {
            break;
        }
    }

    let stop = if budget == 0 {
        TickStop::NoSlots
    } else if report.spawn_hold.is_some() {
        TickStop::SpawnHold
    } else if captain_capped {
        TickStop::CaptainCap
    } else if overflow {
        TickStop::WeightOverflow
    } else if exhausted {
        TickStop::PoolDrained
    } else if passes >= MAX_PASSES_PER_TICK {
        TickStop::PassLimit
    } else if gave_up > 0 {
        TickStop::SlotDraws
    } else {
        TickStop::Filled
    };

    // Rows nothing resolved wait for a later tick. Every free slot taken,
    // by an offer or a draw (a step spawned into it, or a spawn still
    // holding it; `budget` excludes the offers' slots): the cap held
    // them. Otherwise the draw stopped short of them, and a spawn hold still
    // standing names the wait (#17721).
    let undrawn = report
        .queue
        .iter()
        .filter(|r| r.disposition.is_none())
        .count();
    let wait = if report.dispatched + pending >= limits.free_slots {
        CapacityWait::Slots
    } else {
        report
            .spawn_hold
            .as_deref()
            .map_or(CapacityWait::DrawStopped, wait_of_hold)
    };
    for row in report.queue.iter_mut().filter(|r| r.disposition.is_none()) {
        row.disposition = Some(Qd::DeferredCapacity);
    }
    report.defer_by(wait, undrawn);
    // The plan order: the draws as taken, then every pooled item not drawn.
    let drawn: BTreeSet<(usize, u32)> = order.iter().copied().collect();
    for c in draw.remaining() {
        if !drawn.contains(&(c.workspace_idx, c.target())) {
            order.push((c.workspace_idx, c.target()));
        }
    }
    report.plan_order = order;
    let views: Vec<ItemDrawWorkspace<'_>> = workspaces
        .iter()
        .map(|w| ItemDrawWorkspace {
            idx: w.idx,
            repo: &w.repo,
            excluded: &w.weighing.excluded,
        })
        .collect();
    report.item_draw = item_draw_record(
        seed.minute,
        &seed.host,
        seed.tick_counter,
        &views,
        &ItemDrawPool {
            draw: &draw,
            draws: &draws,
            overflow,
        },
    );
    // The draws a gate or the claim refused, beside the weight-0 counts, so
    // a refused draw is visible on the record (the integrated review's M1).
    if let Some(record) = report.item_draw.as_mut() {
        // The merge steps a merge this tick spawned held back (#12494).
        for (idx, &count) in &deferred {
            let repo = by_idx
                .get(idx)
                .map_or("repo_unresolved", |w| w.repo.as_str());
            record.excluded.push(PickItemExclusion {
                repo: repo.to_string(),
                reason: format!("deferred_{PASS_MERGE}"),
                skip_reason: PickSkipReason::InFlight,
                count,
            });
        }
        for (idx, &count) in &overlaps {
            let repo = by_idx
                .get(idx)
                .map_or("repo_unresolved", |w| w.repo.as_str());
            record.excluded.push(PickItemExclusion {
                repo: repo.to_string(),
                reason: "deferred_file_overlap".to_string(),
                skip_reason: PickSkipReason::OverlapChain,
                count,
            });
        }
        for (idx, reasons) in &refused {
            let repo = by_idx
                .get(idx)
                .map_or("repo_unresolved", |w| w.repo.as_str());
            for (reason, &count) in reasons {
                record.excluded.push(PickItemExclusion {
                    repo: repo.to_string(),
                    reason: format!("refused_{reason}"),
                    skip_reason: refusal_skip(reason),
                    count,
                });
            }
        }
    }
    let merge_concurrency = workspaces
        .iter()
        .map(|w| w.merge_concurrency)
        .max()
        .unwrap_or(0);
    let merge_eligible = workspaces.iter().map(|w| w.merge_eligible).sum::<usize>();
    let merges_in_flight = workspaces.iter().map(|w| w.merges_in_flight).sum::<usize>()
        + merging.values().sum::<usize>();
    StepTick {
        report,
        passes: pass_counts,
        draws: draws_taken,
        budget,
        stop,
        merge_deferred,
        merge_concurrency,
        merge_eligible,
        merges_in_flight,
        draws_unspawned,
    }
}

/// The attempt on `key` outlasted the tick (#14560): its item still waits.
fn note_pending(report: &mut TickReport, key: &PriorityCandidate) {
    resolve(&mut report.queue, key, Qd::DeferredCapacity, Some(SPAWN_PENDING.to_string()));
    report.defer(CapacityWait::SpawnWait);
}

/// Resolve the still-open queue row of `key` (the first one: an item has
/// one row per tick). `false` when none was open.
fn resolve(
    rows: &mut [TickQueueRow],
    key: &PriorityCandidate,
    d: Qd,
    detail: Option<String>,
) -> bool {
    crate::work_finder::ready_queue::resolve(rows, key, d, detail)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "tick_tests.rs"]
pub(crate) mod tests;
