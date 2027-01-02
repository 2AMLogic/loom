//! Spawning one step (Issue #11906; design #11894 §4.4 and §5).
//!
//! The step engine draws an item and the role its state calls for; this is
//! the launch. One step is one `/loom:<role> <N>` session
//! ([`StepRole::prompt`]) through the workspace's `spawn-worker.sh`, tracked
//! in the sweep registry as `SweepKind::Step` so the reaper, roll pause,
//! occupancy and restore all see it (#11898).
//!
//! # Resolvers
//!
//! A step runs with its **role's** resolvers, never the sweep's: the role
//! runner's runtime admission and pool gate for that role
//! (`runtime_admission::resolve_and_admit` then
//! `role_runner::runtime_preflight::check`, preference walk included), and
//! the role's model, effort and service tier (`roleModels` / `roleEfforts` /
//! `roleServiceTiers`, the role draw's model when one picked the tap, #7894's
//! reconciliation, #5028's mismatch refusal). Only a Builder step keeps the
//! per-issue experiment arm
//! (`model_dispatch.rs`). A binding whose only unmet requirement is
//! repository isolation is admitted on private-clone containment (#8787),
//! as a role run is. A refused gate refuses the step before any claim.
//!
//! # Claims (B1)
//!
//! - **Builder:** today's pre-claim: the `issue-<N>` lock, `loom:issue` →
//!   `loom:building`, the issue lease naming `step=builder`, and the
//!   dispatch-started renewal loop. `LOOM_SWEEP_CLAIM_OWNED` tells the
//!   prompt the claim is its invoker's.
//! - **Every other role:** the item's lock, then **only** the role-keyed
//!   lease (`lease pr claim --role <role> --step <step>`, under the step's
//!   sweep id). The prompt applies the claim label itself: Judge, Doctor,
//!   Curator and Champion all read a fresh claim label as another agent's.
//!   The session's own `lease pr claim` (no `--step`) resolves the same
//!   sweep id from `LOOM_TERMINAL_ID`; a lease is owned by role, host and
//!   sweep, the step being metadata (#11950), so it re-attaches to the
//!   pre-taken lease instead of standing down.
//!
//! # Landed work (#12251)
//!
//! Before a Builder step claims an issue, the forge is asked once whether
//! its work already landed: a merged PR that closes it, or one built on its
//! own `feature/issue-N` branch into the default branch
//! (`work_finder::landed_prefilter::landed_at_spawn`). A landed issue is
//! routed to Curator, the step is refused `already_landed`, and the Builder
//! is held off it fleet-wide ([`SweepRegistry::hold_landed_builder`]).
//!
//! # Running CI (#15972)
//!
//! Before a Judge step claims a PR, the forge is asked once whether CI is
//! still running young at its current head (`ci_pending_at_spawn`). The step
//! draw's per-tick hold reads only the first few Judge heads in item order
//! and draws the rest unread, so on a repo with many PRs in CI nearly every
//! drawn Judge step spent its session reporting "CI pending" (544 such steps
//! on one host in one day, 94% of them heads that hold never read). Running
//! CI refuses the step [`CI_PENDING_REASON`] before any claim, and the
//! step-outcome ledger cools the pair like a `ci_pending` no-op. An
//! unreadable read, CI pending past the 6 h cap, and a head that already has
//! a completed failure a Judge can read mid-run (#15946, the `ci_gate` rule)
//! spawn as before: the saving never starves a PR, nor delays a verdict
//! whose evidence is final.
//!
//! # The status broker (#16588)
//!
//! A `champion_merge` step whose repository runs `champion.mergeMode=queue`
//! and whose status route requires the trusted broker
//! (`forge.mergeQueue.statusCommand` resolved from the host's registered
//! workspace, machine policy, or an earlier route record) cannot run in a
//! private-clone session: the container mounts neither the workspace's fleet
//! tier, nor the machine policy, nor the registry that resolves it, and the
//! handoff there fell through to the direct writer and failed after the
//! grant. The launch bars containment for such a step, so the preference walk
//! falls through to a host-checkout runtime; with none left, the step is
//! refused [`status_route::BROKER_UNAVAILABLE_REASON`] before any claim. The
//! child carries the required target's slug as
//! `LOOM_MERGE_QUEUE_BROKER_REQUIRED`, so a session that cannot see the
//! requirement still refuses before any grant.
//!
//! A protected merge (#16710) is barred the same way, for that PR alone:
//! registering its revert watch needs the host daemon's control socket. With
//! no host-checkout runtime left the step is refused
//! [`placement::HOST_CHECKOUT_REQUIRED_REASON`].
//!
//! # The Codex escalation (#16802)
//!
//! After two Builder attempts on an issue ran on the GLM route and failed
//! ([`crate::step_dispatch::glm_escalation`]), the issue's next Builder draw
//! is pinned to Codex: the launch admission runs over that one tap alone, so
//! it never falls back to Claude, and a host with no Codex headroom refuses
//! the step [`glm_escalation::WAIT_REASON`] before any claim. The decision is
//! the ledger's, read under the lock; the issue inputs that can reset it are
//! read with the lock released. An operator pin still wins. The escalated
//! launch carries its reason to its `loom.dispatch.step` span and its
//! `loom.sweep` close as `loom.role_draw.escalated*`.
//!
//! # The captain (#12450)
//!
//! With `fleetDispatch.enabled`, the claim is asked of the fleet-dispatch
//! server first ([`crate::fleet_dispatch::worker::claim`]), after the roll gate and
//! before the landed check and the pre-claim, so a refusal makes no forge
//! call at all. A grant runs everything below unchanged; a refusal after it
//! is sent back as `refuse` with its token, and the step's end as `release`.
//! With the flag off the call is never made.
//!
//! # A deferred lease comment (#17576)
//!
//! A merge, a review or a fix may start on the captain's grant while the
//! captain's write gate stands (GitHub blocked content creation, or the
//! fleet's budget is out), by the operator's `defer-write` ruling of
//! 2026-12-22. Such a step asks with `defer_lease`, and a grant answered
//! `lease_deferred` changes two things here and nothing else: the pre-claim
//! runs every check of `lease pr claim` and writes nothing
//! (`--lease-deferred`), and after the spawn the daemon writes the comment
//! itself ([`lease`]) once the gate admits it. Until then the step's claim
//! is the captain's table alone; the session's own `lease pr` reads the
//! deferral beside its lease file. A Builder's claim is never deferred: its
//! label flip is idempotent, so its lease comment's forge order is its only
//! cross-host mutex. Nor is a granted Doctor's: the cycle grant is consumed
//! only once the step holds its lease.
//!
//! # After the spawn
//!
//! Every step's lease is renewed while it runs ([`lease`]); every step has
//! its role's timeout, and the reaper kills a step past it ([`timeout`]);
//! its end emits the role tick's capture ([`capture`]).

use super::lease_step::LeaseWrite;
use super::*;
use crate::forge_merge_queue::status_route::{self, HOST_BROKER_CONTAINMENT_NOTE};
use crate::main_ci_watch::placement;
use crate::observability::ops::dispatch_step::{self, StepDispatch};
use crate::pr_planning::CiGateReading;
use crate::runtime_preference::role_draw::RoleDrawRecord;
use crate::step_dispatch::{
    doctor_grant::Reservation,
    glm_escalation::{self, Escalation},
    rate_limit_retry::{self, RelaunchPlan},
};
use crate::step_role::StepRole;
use crate::tokens_pool::private_workspace::{containment::Preparer, JobKind};

mod builder_pr_recovery;
mod builder_rollback;
pub(crate) mod capture;
pub(super) mod claude_command;
pub(crate) use claude_command::UNRESOLVED;
pub mod draw_claims;
pub mod ended;
pub(crate) mod failure_facts;
pub mod launch_gate;
pub(crate) mod lease;
mod pool_state;
pub(crate) mod span;
pub(crate) mod timeout;
mod unlocked;
pub(crate) use unlocked::blocking;

pub use timeout::step_timeout;
pub use unlocked::StepSpawnTimings;

/// The weight terms of the draw that picked a step (#12185), so the
/// `loom.dispatch.step` span can plot selection probability against item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepDrawTerms {
    /// The item's integer draw weight.
    pub weight: u64,
    /// The pool's total weight at that draw: `weight / total_weight` is the
    /// item's probability.
    pub total_weight: u64,
    /// `n_items`: the item's repo's items in the pool.
    pub repo_items: usize,
    /// `in_flight_repo`: the repo's items someone worked on.
    pub in_flight_repo: usize,
}

/// One step the engine asks to spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSpawnRequest {
    pub item: u32,
    pub role: StepRole,
    /// The classifier step, even for a draw without comparable inputs.
    /// Several steps share a launch role. Absent on a standalone launch.
    pub queue_step: Option<crate::work_finder::step_item::Step>,
    /// 1-based draw attempt within the slot (design §4.2 step 4).
    pub draw_attempt: u32,
    /// Which stage-entry source answered the item's age (design §4.3).
    pub age_source: String,
    /// Whether the step resumes a paused session.
    pub resumed: bool,
    /// The draw that picked it; `None` for a step not drawn (a resume).
    pub draw: Option<StepDrawTerms>,
    /// The item's story points from the classifier (#12957,
    /// [`crate::work_finder::step_item::Item::story_points`]): a telemetry
    /// fact only, never a gate. `None` when unsized or not drawn.
    pub story_points: Option<u32>,
    /// The standing-authorization digest the item's Champion hold recorded
    /// (#13029): read at the step's end for `champion.run`'s `auth_before`.
    /// `None` for a legacy hold or an item with no hold.
    pub hold_auth: Option<String>,
    /// The release that made this Champion hold drawable, for the next rung.
    pub hold_observation: Option<crate::step_dispatch::reeval_ladder::HoldObservation>,
    /// The step's kind and what the draw saw of its PR (#16722): sent with
    /// the captain claim, kept on the grant, and sent again with a
    /// no-progress release. `None` for a step not compared by input or one
    /// whose inputs the draw could not read whole.
    pub inputs: Option<crate::fleet_dispatch::table::Inputs>,
    /// #16709: the runtimes an independent second-review Judge step must
    /// not run on (those that already approved the head). Empty for every
    /// other step, which leaves the launch unchanged.
    pub exclude_runtimes: Vec<String>,
    /// #17447: the operator's one-cycle grant a capped PR's Doctor step is
    /// drawn under. Once the step holds the PR's lease the launch consumes
    /// it (`step_dispatch::doctor_grant::consume`) — one pass, at the
    /// granted head — and the session's prompt carries its scope. `None`
    /// for every other step.
    pub cycle_grant: Option<crate::champion_hold::doctor_grant::Grant>,
    /// #16710: this Champion merge step's PR is a protected merge at its live
    /// head, so only a session that can register the revert watch with the
    /// host daemon may take it: the launch bars private-clone containment
    /// ([`crate::main_ci_watch::placement`]). `false` for every other step.
    pub host_checkout: bool,
    /// The issue a PR step's PR closes, when the draw knew it: recorded in
    /// the PR lock for `scope.memory`. `None` for an issue step, whose item
    /// is the issue, and when the link is unknown.
    pub linked_issue: Option<u32>,
    /// #17963: the host credentials the item declares
    /// (`<!-- loom:capability=<name> -->`, ANDed). The launch lands only on a
    /// runtime whose execution environment holds every one; a pin, an
    /// escalation or a relaunch onto one that does not is refused
    /// `capability_missing`. Empty for an unmarked item, which changes nothing.
    pub required_capabilities: Vec<String>,
}

impl StepSpawnRequest {
    /// A first-draw, fresh step on `item` for `role`, its age source unknown.
    #[must_use]
    pub fn new(item: u32, role: StepRole) -> Self {
        Self {
            item,
            role,
            queue_step: None,
            draw_attempt: 1,
            age_source: "unknown".to_string(),
            resumed: false,
            draw: None,
            story_points: None,
            hold_auth: None,
            hold_observation: None,
            inputs: None,
            exclude_runtimes: Vec::new(),
            cycle_grant: None,
            host_checkout: false,
            linked_issue: None,
            required_capabilities: Vec::new(),
        }
    }

    /// Keep the lease until a failed launch has cancelled its receipt. Both
    /// spawn paths use this boundary, including the unlocked roll recheck.
    fn launch_claimed<T>(
        &self,
        target: Option<&(PathBuf, PathBuf, String)>,
        lease: Option<&str>,
        launch: impl FnOnce(Option<uuid::Uuid>) -> std::result::Result<T, StepRefusal>,
    ) -> std::result::Result<(T, Option<Reservation>), StepRefusal> {
        match (&self.cycle_grant, lease) {
            (Some(grant), Some(sweep)) if self.role == StepRole::Doctor => {
                crate::step_dispatch::doctor_grant::launch(
                    target,
                    self.item,
                    grant,
                    sweep,
                    |nonce| launch(Some(nonce)),
                )
            }
            (Some(_), _) => Err(StepRefusal::new(
                crate::step_dispatch::doctor_grant::REASON_UNVERIFIED,
                "a cycle grant requires the Doctor lease",
            )),
            (None, _) => launch(None).map(|launched| (launched, None)),
        }
    }

    fn kind(&self) -> SweepKind {
        SweepKind::Step {
            item: self.item,
            role: self.role,
        }
    }
}

/// Why a step was not spawned. `reason` is a closed token: the
/// `loom.dispatch.step` span's `loom.dispatch.reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRefusal {
    pub reason: &'static str,
    pub detail: String,
    /// How the pre-claim ran, when it was the refusal (#12183).
    pub claim: Option<Box<lease::ClaimFacts>>,
    /// The captain's assignment the refusal gave back (#12450).
    pub assignment_id: Option<Box<str>>,
    /// What the captain's refusal said beyond its reason (#12707).
    pub captain: Option<Box<crate::fleet_dispatch::worker::Refusal>>,
    /// Seconds the captain says its hold lasts (`retry_after_s`), for a
    /// `captain_cooldown` refusal that carried one (#12704).
    pub hold_secs: Option<u32>,
    /// The confirmed writer rate limit behind a `writer_rate_limited`
    /// refusal (#13746): the typed handoff the claim child emitted, with the
    /// facts the spawn records as a route hold. `None` for every other
    /// refusal.
    pub writer_limit: Option<Box<crate::writer_limit::WriterLimited>>,
    /// GitHub's content-creation block behind a `content_creation_blocked`
    /// refusal (#17575): the handoff the claim child emitted (or the lease
    /// comment's own stderr, for a Builder step), so `give_back` tells the
    /// captain, which holds the fleet. `None` for every other refusal.
    pub content_block: Option<Box<crate::writer_limit::ContentBlock>>,
    /// The runtime reported no usable seat. The captain and the local draw
    /// both use this signal to back off after a launch refusal.
    pub(crate) seat_unavailable: bool,
    pub ci_gate: Option<Box<CiGateReading>>,
    /// #16802: the Builder escalation the refused draw was pinned by, when
    /// one was in force: its span says the attempt was escalated.
    pub escalation: Option<Box<crate::step_dispatch::glm_escalation::Escalation>>,
}

impl StepRefusal {
    pub(crate) fn new(reason: &'static str, detail: impl std::fmt::Display) -> Self {
        Self {
            reason,
            detail: detail.to_string(),
            claim: None,
            assignment_id: None,
            captain: None,
            hold_secs: None,
            writer_limit: None,
            content_block: None,
            seat_unavailable: false,
            ci_gate: None,
            escalation: None,
        }
    }

    /// #17575: GitHub refused the lease comment as content creation
    /// (`block`): no claim taken, and the captain is told, so every host
    /// stands down until the block lifts.
    pub(crate) fn content_block(block: crate::writer_limit::ContentBlock) -> Self {
        let mut refusal = Self::new(
            crate::writer_limit::CONTENT_BLOCK_OUTCOME,
            format!(
                "GitHub blocked content creation ({}) — no claim taken; the captain holds the fleet",
                block.stage.as_str()
            ),
        );
        refusal.content_block = Some(Box::new(block));
        refusal
    }

    /// #16802: the refusal of a draw this escalation pinned to Codex.
    fn with_escalation(mut self, escalation: Option<&Escalation>) -> Self {
        self.escalation = escalation.map(|escalation| Box::new(escalation.clone()));
        self
    }

    fn with_seat_unavailable(mut self, seat_unavailable: bool) -> Self {
        self.seat_unavailable |= seat_unavailable;
        self
    }

    fn with_ci_gate(mut self, reading: Option<Box<CiGateReading>>) -> Self {
        self.ci_gate = self.ci_gate.or(reading);
        self
    }

    /// A refusal of the fleet-dispatch server's (#12450): no forge call ran.
    pub(crate) fn captain(
        reason: crate::fleet_dispatch::proto::RefusalReason,
        refusal: crate::fleet_dispatch::worker::Refusal,
    ) -> Self {
        let hold_secs = refusal
            .retry_after_s
            .map(|s| u32::try_from(s).unwrap_or(u32::MAX));
        Self {
            captain: Some(Box::new(refusal)),
            hold_secs,
            ..Self::new(
                crate::fleet_dispatch::worker::refusal_token(reason),
                format!("the fleet-dispatch server refused the claim ({})", reason.as_str()),
            )
        }
    }
}

/// Ask the captain for `item` (#12450, module docs): `Ok(Some(grant))`,
/// `Ok(None)` to claim as today (the flag is off, or the server gave no
/// usable answer), or the refusal.
pub(crate) fn captain_claim(
    root: &Path,
    item: u32,
    role: StepRole,
    inputs: Option<&crate::fleet_dispatch::table::Inputs>,
    defer_lease: bool,
) -> std::result::Result<Option<crate::fleet_dispatch::worker::Grant>, StepRefusal> {
    use crate::fleet_dispatch::worker::Ask;
    match crate::fleet_dispatch::worker::claim(root, item, role, inputs, defer_lease) {
        Ask::Off | Ask::FailOpen => Ok(None),
        Ask::Granted(grant) => Ok(Some(grant)),
        Ask::Refused(reason, refusal) => Err(StepRefusal::captain(reason, refusal)),
    }
}

/// Return the captain grant after the caller has accounted for the refusal.
fn give_back(
    grant: &crate::fleet_dispatch::worker::Grant,
    refusal: &StepRefusal,
    relaunch_in_s: Option<u64>,
) {
    let reason = if refusal.seat_unavailable {
        crate::session_exec::refusal::SEAT_BUSY_REASON
    } else {
        refusal.reason
    };
    crate::fleet_dispatch::worker::refuse_for_relaunch(
        grant,
        reason,
        refusal
            .content_block
            .as_deref()
            .and_then(|b| b.retry_after_s),
        relaunch_in_s,
    );
}

impl std::fmt::Display for StepRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "step refused ({}): {}", self.reason, self.detail)
    }
}

impl std::error::Error for StepRefusal {}

/// What a step launches with: its role's resolvers' answer.
pub(crate) struct StepLaunch {
    command: claude_command::ClaudeCommand,
    pub(crate) admission: crate::runtime_preference::DispatchAdmission,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    /// The configured model before any selection-time fallback (#13873);
    /// `Some` exactly when [`Self::model`] was resolved. Telemetry's
    /// `loom.step.model_configured`.
    pub(crate) model_configured: Option<String>,
    /// The selection-time fallback that changed configured → launched
    /// (#13873), when one fired.
    pub(crate) model_fallback: Option<crate::sweep_registry::model_fallback::ModelFallbackDecision>,
    /// #16148: the model the admitted **native** profile launches with — the
    /// model of a `StepLaunch` whose [`Self::model`] is `None` because the
    /// harness resolves its own. Read on the launcher's own profile lookup,
    /// so `loom.step.model_launched` names it before the child opens a span.
    pub(crate) profile_model: Option<String>,
    /// A private-clone containment selection (#8787), when admission needed
    /// one; the launch uses exactly it.
    pub(crate) selection: Option<crate::tokens_pool::private_workspace::dispatch::Selection>,
    /// #16802: the Builder escalation that pinned this launch to Codex, when
    /// one did. Rides to the step's spans.
    pub(crate) escalation: Option<crate::step_dispatch::glm_escalation::Escalation>,
}

impl StepLaunch {
    /// The saved session that survived runtime and seat admission.
    pub(crate) fn resume(&self) -> Option<&super::resume_handle::RollResumeLaunch> {
        self.command.resume.as_ref()
    }

    /// The runtime the launch admitted (`LOOM_RUNTIME` of the child), if any.
    pub(crate) fn runtime(&self) -> Option<&str> {
        self.admission.admitted.as_ref().map(|a| a.runtime.as_str())
    }
}

/// The runtimes a launch must leave out (#16709's request exclusions, and a
/// fallback relaunch's given-up runtimes, #16601), without copying the
/// request's list when there is nothing to add.
fn launch_exclusions<'a>(
    request: &'a StepSpawnRequest,
    relaunch: Option<&RelaunchPlan>,
) -> std::borrow::Cow<'a, [String]> {
    let given_up = relaunch.map(RelaunchPlan::excluded).unwrap_or_default();
    if given_up.is_empty() {
        return std::borrow::Cow::Borrowed(&request.exclude_runtimes);
    }
    let mut all = request.exclude_runtimes.clone();
    for runtime in given_up {
        if !all.contains(runtime) {
            all.push(runtime.clone());
        }
    }
    std::borrow::Cow::Owned(all)
}

/// #16709: an independent-review Judge step (`request.exclude_runtimes`
/// non-empty) whose admitted runtime is one it must not run on, or that no
/// runtime was admitted for, is refused before any lock, claim or session:
/// the review it is drawn for must come from another runtime. The draw
/// can offer it again on a host with an eligible runtime.
pub(crate) fn excluded_runtime_refusal(
    request: &StepSpawnRequest,
    launch: &StepLaunch,
) -> Option<StepRefusal> {
    if request.exclude_runtimes.is_empty() {
        return None;
    }
    match launch.runtime() {
        Some(r) if !request.exclude_runtimes.iter().any(|x| x == r) => None,
        admitted => Some(StepRefusal::new(
            crate::step_dispatch::tick::REFUSAL_RUNTIME_EXCLUDED,
            format!(
                "an independent second review of #{} must run on a runtime other than {} \
                 (admitted: {}, #16709)",
                request.item,
                request.exclude_runtimes.join(","),
                admitted.unwrap_or("none")
            ),
        )),
    }
}

/// A spawned step awaiting its account-selection poll, which the caller runs
/// with the registry lock released ([`poll_and_classify_spawned_child`]),
/// then hands back to [`SweepRegistry::finish_step_spawn`] (#6592's split).
pub(super) struct PreparedStep {
    pub child: Child,
    pub header_anchor: String,
    pub log_path: PathBuf,
    rejection: Option<crate::worker_spawn::rejection::Receiver>,
    request: StepSpawnRequest,
    sweep_id: SweepId,
    launch: StepLaunch,
    /// How the won pre-claim ran, for the `spawned` span (#12183).
    claim: Option<lease::ClaimFacts>,
    /// The captain's grant, when it gave one (#12450).
    assignment: Option<crate::fleet_dispatch::worker::Grant>,
    ci_gate: Option<Box<CiGateReading>>,
    grant_reservation: Option<Reservation>,
    grant_refusal: Option<&'static str>,
    _mid_spawn: roll_gate::MidSpawn,
}

impl PreparedStep {
    fn poll(&mut self) -> (String, String, Option<&'static str>) {
        let observed =
            poll_and_classify_spawned_child(&mut self.child, &self.log_path, &self.header_anchor);
        if self.grant_reservation.is_some() {
            let exited = matches!(self.child.try_wait(), Ok(Some(_)));
            self.grant_refusal = settle_grant_preflight(
                &mut self.grant_reservation,
                &self.log_path,
                &self.header_anchor,
                exited,
                false,
            );
        }
        observed
    }
}

/// Resolve only evidence from this dispatch. Token selection itself does
/// not start the CLI. A missing marker or log leaves launch status unknown.
fn settle_grant_preflight(
    reservation: &mut Option<Reservation>,
    log_path: &Path,
    anchor: &str,
    exited: bool,
    launch_rejected: bool,
) -> Option<&'static str> {
    let grant = reservation.as_ref()?;
    let evidence = std::fs::read_to_string(log_path)
        .ok()
        .and_then(|log| {
            // A later line imitating a dispatch header must not hide that
            // this dispatch already crossed the runtime's start boundary.
            let dispatch = log
                .match_indices(crash_signals::DISPATCH_HEADER_MARKER)
                .find_map(|(index, _)| {
                    let region = &log[index..];
                    region
                        .lines()
                        .next()?
                        .split_whitespace()
                        .any(|part| part == anchor)
                        .then_some(region)
                })?;
            grant_preflight(dispatch, exited, launch_rejected, grant.refusal_nonce)
        })
        .or_else(|| (exited && launch_rejected).then_some(Err("spawn_failed")))?;
    match evidence {
        Ok(()) => grant.started(),
        Err(_) => {
            if let Err(error) = grant.cancel() {
                log::warn!("doctor_grant: {error}");
            }
        }
    }
    *reservation = None;
    evidence.err()
}

fn grant_preflight(
    region: &str,
    exited: bool,
    launch_rejected: bool,
    refusal_nonce: uuid::Uuid,
) -> Option<Result<(), &'static str>> {
    use crate::session_exec::{
        CODEX_STARTED_MARKER, CODEX_TRANSPORT_ADMITTED, CODEX_TRANSPORT_REFUSED,
    };

    // Older adapters also printed this line before starting session-exec.
    // Only an explicitly direct start or evidence from Codex itself spends
    // the grant. A launch without decisive evidence stays reserved.
    const CODEX_ADAPTER_START: &str = "# LOOM_CLI_START runtime=codex";
    const CODEX_DIRECT_START: &str = "# LOOM_CLI_START runtime=codex transport=direct";
    let codex_offset = region
        .match_indices(CODEX_ADAPTER_START)
        .find(|(offset, _)| *offset == 0 || region.as_bytes()[*offset - 1] == b'\n')
        .map(|(offset, _)| offset);
    let before_codex = codex_offset.map_or(region, |offset| &region[..offset]);
    let transport = region
        .lines()
        .find(|line| matches!(*line, CODEX_TRANSPORT_ADMITTED | CODEX_TRANSPORT_REFUSED));
    let started = before_codex.lines().any(|line| {
        line.starts_with(crash_signals::CLI_START_MARKER)
            || line == crash_signals::CLAUDE_CLI_START_MARKER
    }) || region
        .lines()
        .any(|line| matches!(line, CODEX_DIRECT_START | CODEX_STARTED_MARKER))
        || codex_offset.is_some_and(|offset| {
            crate::roll_pause::resume::parse_codex_session_id(&region[offset..]).is_some()
        });
    if started {
        return Some(Ok(()));
    }
    if exited {
        if crash_signals::is_no_usable_account_death(before_codex) {
            return Some(Err("token_selection_failed"));
        }
        let worker_refusal = crate::session_exec::worker_refusal_report(refusal_nonce);
        if launch_rejected
            || transport == Some(CODEX_TRANSPORT_REFUSED)
            || (transport == Some(CODEX_TRANSPORT_ADMITTED)
                && region.lines().any(|line| line == worker_refusal))
            || before_codex.lines().any(|line| {
                matches!(line.trim(), "# MCP_PREFLIGHT_FAILED" | "# AUTH_PREFLIGHT_FAILED")
            })
        {
            return Some(Err("spawn_failed"));
        }
    }
    None
}

/// The prompt for a fresh step. For a granted Doctor step (#17447), attach
/// the flag to the invocation and preserve the operator's scope below it.
pub(crate) fn step_prompt(
    item: u32,
    role: StepRole,
    grant: Option<&crate::champion_hold::doctor_grant::Grant>,
) -> String {
    let base = role.prompt(item);
    let Some(grant) = grant else {
        return base;
    };
    let scope = if grant.scope.is_empty() {
        "Doctor's ordinary scope for this PR's outstanding findings (the operator named no narrower scope)"
    } else {
        &grant.scope
    };
    format!(
        "{base} --cycle-grant\n\nOperator cycle grant (#17447) from {by} at {head}. \
         Verify this exact head at claim. Include `--cycle-grant-id {id}` in the \
         forge doctor-handback command to record your submitted head. Keep the blocked hold in force.\n\n\
         Authorized scope\n{scope}",
        id = grant.id, by = grant.by, head = grant.head,
    )
}

/// Match the sandbox a fresh daemon step would get from spawn-codex.sh.
/// The daemon passes --dangerously-skip-permissions (workspace-write).
/// A container boundary still needs the adapter's live posture check.
fn codex_step_sandbox_matches(
    record: &crate::step_dispatch::session_ledger::SessionRecord,
) -> bool {
    let setting = |key: &str, default: &str| {
        std::env::var_os(key)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default.into())
    };
    let requested = setting("LOOM_CODEX_SANDBOX", "workspace-write");
    let Some(mode @ ("read-only" | "workspace-write" | "danger-full-access")) = requested.to_str()
    else {
        return false;
    };
    let container = match setting("LOOM_CODEX_SESSION_EXEC", "auto").to_str() {
        Some("0") => false,
        Some("1") => true,
        Some("auto") => record.session_store.as_deref().is_some_and(|home| {
            crate::tokens_pool::session_lifecycle::is_session_managed(Path::new(home))
        }),
        _ => return false,
    };
    if container != record.container.is_some() {
        return false;
    }
    let effective = if container {
        match setting("LOOM_CODEX_CONTAINER_SANDBOX", "off").to_str() {
            Some("off") => "danger-full-access",
            Some("codex") => mode,
            _ => return false,
        }
    } else {
        mode
    };
    record.sandbox.as_deref() == Some(effective)
}

/// The adapter takes a resume prompt verbatim. When changing roles the
/// previous session has never received the new role's instructions, and a
/// minimal launch may have the role's slash command disabled.
fn step_resume_prompt(
    root: &Path,
    record: &crate::step_dispatch::session_ledger::SessionRecord,
    role: StepRole,
) -> Option<String> {
    use crate::expand_prompt_cli::{expand_adapter_role_prompt, resolve_effective_prompt_profile};
    let reminder = crate::step_dispatch::session_ledger::resume_prompt(record, role);
    if record.role == role {
        return Some(reminder);
    }
    let invocation = role.prompt(record.item);
    let requested = crate::worker_spawn::prompt::resolve_prompt_profile(
        &crate::config_resolver::resolve_effective_config(root),
        Some(role.role_name()),
        std::env::var("LOOM_PROMPT_PROFILE").ok().as_deref(),
    );
    let profile = resolve_effective_prompt_profile(
        &requested,
        &record.runtime,
        None,
        Some(&invocation),
        root,
    );
    let timeout = step_timeout(root, role).as_secs().to_string();
    let instructions =
        expand_adapter_role_prompt(root, &invocation, profile, None, Some(&timeout), None);
    // An unresolved invocation is passed through by the adapter. The full
    // prompt must also fit in a single environment variable and argument.
    if instructions == invocation || instructions.contains('\0') {
        return None;
    }
    let prompt = format!("{reminder}\n\n{instructions}");
    (prompt.len() <= 100_000).then_some(prompt)
}

fn non_empty(value: String) -> Option<String> {
    let value = value.trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// #16802: log the Codex-pin decision the ledger made for `item`'s Builder
/// draw once its streak of failed GLM-route attempts reached the threshold.
pub(crate) fn note_builder_escalation(item: u32, escalation: Option<&Escalation>) {
    match escalation {
        Some(escalation) => log::info!(
            "sweep_registry: builder step on #{item} is escalated to {} after {} failed {} \
             attempt(s) (#16802)",
            glm_escalation::ESCALATION_ROUTE,
            escalation.failures,
            escalation.from
        ),
        None => log::info!(
            "sweep_registry: builder step on #{item} draws as usual: its issue inputs moved \
             since the last GLM failure, so the streak is reset (#16802)"
        ),
    }
}

/// Whether issue `item`'s work already landed, asked of the forge right
/// before a Builder step claims it (#12251): the merged PR when it did.
/// `target` is the registry's `(gh, root, slug)`.
pub(crate) fn landed_at_spawn(target: &(PathBuf, PathBuf, String), item: u32) -> Option<u32> {
    let (gh_bin, root, slug) = target;
    crate::work_finder::landed_prefilter::landed_at_spawn(gh_bin, root, slug, item)
}

/// The refusal of a Builder step on an issue whose work landed by `pr`.
pub(crate) fn landed_refusal(item: u32, pr: u32) -> StepRefusal {
    StepRefusal::new(
        ALREADY_LANDED_REASON,
        format!("issue #{item} is still open but PR #{pr}, which lands it, has merged"),
    )
}

/// The spawn refusal of a Judge step whose head's CI is still running
/// (#15972). Refused before any claim; the step-outcome ledger cools the
/// pair like a `ci_pending` no-op, so a PR whose CI runs for an hour is
/// asked once per cooldown, not once per tick.
pub const CI_PENDING_REASON: &str = "ci_pending";

/// The head of PR `item` with the gate's reading of it, asked of the forge
/// right before a Judge step claims it (#15972): the one moment pending CI
/// costs a model session, so one read per spawn like
/// [`landed_at_spawn`]'s, where the draw's per-tick hold is budgeted. What
/// was read rides to the step's span (#16728). `target` is the registry's
/// `(gh, root, slug)`.
pub(crate) fn ci_pending_at_spawn(target: &(PathBuf, PathBuf, String), item: u32) -> CiGateReading {
    let (gh_bin, root, _) = target;
    crate::pr_planning::ci_pending_head(root, gh_bin, item)
}

/// The refusal of a Judge step on PR `item` whose `head` has CI running.
pub(crate) fn ci_pending_refusal(item: u32, head: &str) -> StepRefusal {
    StepRefusal::new(
        CI_PENDING_REASON,
        format!(
            "CI is still running at PR #{item}'s head {} (#15972); the step is drawn once it \
             concludes",
            &head[..head.len().min(12)]
        ),
    )
}

/// Map a role tick's pre-spawn refusal to a step refusal. Pure.
pub(crate) fn refusal_of(outcome: &crate::role_runner::RoleTickOutcome) -> StepRefusal {
    use crate::role_runner::{CredentialPool, PoolHold, RoleTickOutcome as O};
    match outcome {
        O::NoTokenPool => StepRefusal::new("no_token_pool", "no credential pool for the runtime"),
        O::PoolExhausted { pool, hold, .. } => {
            StepRefusal::new("pool_exhausted", format!("{outcome:?}")).with_seat_unavailable(
                *pool == CredentialPool::CodexAccounts
                    && matches!(hold, PoolHold::SelfHealing | PoolHold::Unprovisioned),
            )
        }
        O::RuntimeRejected(rejection) => {
            if crate::runtime_preference::is_capability_missing(rejection) {
                StepRefusal::new(
                    crate::capability::CAPABILITY_MISSING_REASON,
                    rejection.refusal_line(),
                )
            } else {
                StepRefusal::new("runtime_rejected", rejection.refusal_line())
            }
        }
        O::ModelRuntimeMismatch(mismatch) => {
            StepRefusal::new("model_runtime_mismatch", mismatch.detail())
        }
        other => StepRefusal::new("admission_refused", format!("{other:?}")),
    }
}

/// The refusal of a `champion_merge` launch whose admission was rejected
/// (#16588): `broker_unavailable` when the target requires the host's status
/// broker and the one-line rejection says a private-clone session was barred
/// for it — so no host-checkout runtime was left on this worker. A protected
/// merge barred for its revert watch (#16710) is `host_checkout_required` the
/// same way. Anything else is the ordinary `runtime_rejected`. Pure.
pub(crate) fn launch_refusal(
    rejection: &crate::runtime_admission::RuntimeRejection,
    broker_target: Option<&str>,
    host_checkout: bool,
) -> StepRefusal {
    let line = rejection.refusal_line();
    if crate::runtime_preference::is_capability_missing(rejection) {
        StepRefusal::new(crate::capability::CAPABILITY_MISSING_REASON, line)
    } else if broker_target.is_some() && line.contains(HOST_BROKER_CONTAINMENT_NOTE) {
        StepRefusal::new(status_route::BROKER_UNAVAILABLE_REASON, line)
    } else if host_checkout && line.contains(placement::HOST_CHECKOUT_CONTAINMENT_NOTE) {
        StepRefusal::new(placement::HOST_CHECKOUT_REQUIRED_REASON, line)
    } else {
        StepRefusal::new("runtime_rejected", line)
    }
}

/// The refusal of a step launch while the disk floor holds (#18036).
pub(super) fn disk_floor_refusal() -> StepRefusal {
    StepRefusal::new(crate::step_dispatch::tick::HOLD_DISK_FLOOR, "below the disk admission floor")
}

impl SweepRegistry {
    fn note_command_resolution(
        &mut self,
        role: StepRole,
        result: &std::result::Result<StepLaunch, StepRefusal>,
    ) {
        match result {
            Err(r)
                if r.reason == UNRESOLVED
                    && self.missing_command_warned.insert(role.role_name()) =>
            {
                log::warn!("sweep_registry: {r}")
            }
            Ok(launch) if launch.runtime() == Some("claude") => {
                self.missing_command_warned.remove(role.role_name());
            }
            _ => {}
        }
    }

    /// The claimed step's launch: the stagger and the child. The caller
    /// unwinds the claim after any grant reservation has been cancelled. `host_gate` (a concurrent tick's spawn, #12298)
    /// also launches through the host-wide gap
    /// ([`launch_gate::HOST_LAUNCH_GATE`]), so children in different repos
    /// launch at least the stagger apart too.
    fn spawn_prepared_step(
        &mut self,
        request: &StepSpawnRequest,
        sweep_id: &str,
        launch: StepLaunch,
        host_gate: bool,
        refusal_nonce: Option<uuid::Uuid>,
    ) -> std::result::Result<PreparedStep, StepRefusal> {
        let (item, role, kind) = (request.item, request.role, request.kind());
        let sweep_id = sweep_id.to_string();
        self.apply_dispatch_stagger();
        let log_path = self.compute_step_log_path(item, role);
        let resume = launch.resume();
        let mut request = request.clone();
        request.resumed = resume.is_some();
        let request = &request;
        let spawn = |reg: &Self| {
            // Avoid expensive preparation if the hold engaged during the stagger.
            if crate::disk_floor::is_held() {
                return Err(anyhow::Error::new(disk_floor_refusal()));
            }
            reg.spawn_child_process_for(
                &kind,
                &log_path,
                &sweep_id,
                launch.model.as_deref(),
                launch.effort.as_deref(),
                None,
                launch.admission.admitted.as_ref(),
                launch.selection.as_ref(),
                resume,
                Some(&launch.command),
                request.cycle_grant.as_ref().zip(refusal_nonce),
            )
        };
        let spawned = if host_gate {
            let gap = self.dispatch_stagger;
            let this = &*self;
            launch_gate::HOST_LAUNCH_GATE.launch(gap, || spawn(this))
        } else {
            spawn(self)
        };
        match spawned {
            Ok(spawned) => Ok(PreparedStep {
                child: spawned.child,
                header_anchor: spawned.header_anchor,
                rejection: spawned.rejection,
                log_path,
                request: request.clone(),
                sweep_id,
                launch,
                claim: None,
                assignment: None,
                ci_gate: None,
                grant_reservation: None,
                grant_refusal: None,
                _mid_spawn: self.roll_gate.enter(),
            }),
            Err(e) => Err(e
                .downcast::<StepRefusal>()
                .unwrap_or_else(|e| StepRefusal::new("spawn_failed", format!("{e:#}")))),
        }
    }

    /// The session this step resumes, when the session ledger (#11913) says
    /// so; `None` runs it fresh. A fresh ledger decision can carry a handoff
    /// summary for the log.
    fn step_session_resume(
        root: &Path,
        request: &StepSpawnRequest,
    ) -> Option<super::resume_handle::RollResumeLaunch> {
        Self::step_session_resume_for(root, request, None)
    }

    fn step_session_resume_for(
        root: &Path,
        request: &StepSpawnRequest,
        admitted_runtime: Option<&str>,
    ) -> Option<super::resume_handle::RollResumeLaunch> {
        use crate::step_dispatch::session_ledger::{self as ledger, Decision};
        // The grant's head and scope enter the session through its fresh prompt.
        if request.cycle_grant.is_some() {
            return None;
        }
        let (item, role) = (request.item, request.role);
        match ledger::decide_for(root, item, role) {
            Decision::Resume(record) if admitted_runtime.is_none_or(|rt| record.runtime == rt) => {
                if record.runtime == "codex" && !codex_step_sandbox_matches(&record) {
                    log::info!(
                        "sweep_registry: {role} step on #{item} runs fresh (sandbox_changed): {}",
                        ledger::handoff(&record, role)
                    );
                    return None;
                }
                let Some(prompt) = step_resume_prompt(root, &record, role) else {
                    log::info!(
                        "sweep_registry: {role} step on #{item} runs fresh (role instructions unavailable): {}",
                        ledger::handoff(&record, role)
                    );
                    return None;
                };
                Some(super::resume_handle::RollResumeLaunch {
                    runtime: record.runtime.clone(),
                    session_id: record.session_id.clone(),
                    prompt,
                    resume_of: format!("step-ledger:{item}:{}", record.role),
                    resume_count: 1,
                    agent_started_at: None,
                    session_store: record.session_store.clone(),
                    account: record.account.clone(),
                    container: record.container.clone(),
                    sandbox: record.sandbox.clone(),
                    inherit_codex_sandbox: true,
                    lease_sweep_id: None,
                })
            }
            Decision::Resume(record) => {
                log::info!(
                    "sweep_registry: {role} step on #{item} runs fresh (runtime_changed): {}",
                    ledger::handoff(&record, role)
                );
                None
            }
            Decision::Fresh { reason, handoff } => {
                if let Some(handoff) = handoff {
                    log::info!(
                        "sweep_registry: {role} step on #{item} runs fresh ({}): {handoff}",
                        reason.as_str()
                    );
                }
                None
            }
        }
    }

    /// A Builder step's claim, claim-then-verify and FAIL CLOSED (#12133). The
    /// label flip is idempotent, so every host "wins" it; the lease comment's
    /// forge order is the only cross-host mutex. So after the flip and the
    /// lease write, the earliest live lease comment must be this step's own:
    /// a peer's earlier one is `claim_lost`; a lease that could not be written,
    /// or an order that could not be read, is `claim_unverified`. (An issue
    /// sweep falls open on an unreadable forge; a step must not.)
    ///
    /// A refusal after the lease write rolls back what this step wrote
    /// ([`builder_rollback`], #12822): its own lease is yielded, so no reader
    /// counts it as a running Builder. The label is restored only when no
    /// peer lease is live; behind a peer's lease it is the winner's claim and
    /// stays.
    fn pre_claim_builder_step(
        &mut self,
        item: u32,
        sweep_id: &str,
    ) -> std::result::Result<(), StepRefusal> {
        use builder_rollback::Loss;
        if self.config.skip_label_flip {
            return Ok(());
        }
        let episode_start = Utc::now();
        self.flip_label_to_building(item)
            .map_err(|e| StepRefusal::new("label_flip_failed", format!("{e:#}")))?;
        let comment = self.write_lease_comment_for(item, sweep_id, Some(StepRole::Builder));
        self.note_label_flip(item);
        let wrote = comment == LeaseWrite::Written;
        let (loss, refusal) = match comment {
            LeaseWrite::Written => {
                match self.resolve_lease_order_strict(item, sweep_id, episode_start) {
                    LeaseOrderDecision::Proceed => {
                        let key = self.builder_lease_key(item, sweep_id);
                        if let Err(e) =
                            crate::cli::lease_renewer::Store::from_env().record_builder_claim(&key)
                        {
                            log::warn!(
                                "Builder step {sweep_id} on #{item}: could not record claim: {e:#}"
                            );
                        }
                        return Ok(());
                    }
                    LeaseOrderDecision::Unverified => (
                        Loss::Unverified,
                        StepRefusal::new(
                            "claim_unverified",
                            "the lease order could not be read back",
                        ),
                    ),
                    LeaseOrderDecision::Yield {
                        earliest_host,
                        earliest_sweep_id,
                    } => {
                        let detail = format!(
                            "a peer's earlier lease holds it ({earliest_host} {earliest_sweep_id})"
                        );
                        (
                            Loss::Peer {
                                host: earliest_host,
                                sweep: earliest_sweep_id,
                            },
                            StepRefusal::new("claim_lost", detail),
                        )
                    }
                    // Not produced in the strict mode; a refusal is the safe reading.
                    LeaseOrderDecision::YieldToLeaselessClaim { .. } => (
                        Loss::Peer {
                            host: "leaseless".to_string(),
                            sweep: "leaseless".to_string(),
                        },
                        StepRefusal::new("claim_lost", "a leaseless claim holds it"),
                    ),
                }
            }
            // #17575: GitHub refused the write as content creation: no claim
            // is taken, and the refusal tells the captain, which holds the fleet.
            LeaseWrite::ContentBlocked(block) => {
                (Loss::Unverified, StepRefusal::content_block(block))
            }
            LeaseWrite::Failed => (
                Loss::Unverified,
                StepRefusal::new(
                    "claim_unverified",
                    "the Builder lease comment could not be written",
                ),
            ),
        };
        Err(self.roll_back_builder_claim(item, sweep_id, wrote, &loss, episode_start, refusal))
    }

    /// Undo a step's claim: the forge claim when one was taken (`claimed`), and
    /// the lock.
    fn unwind_step_claim(&mut self, item: u32, role: StepRole, sweep_id: &str, claimed: bool) {
        // #17576: no step runs under a spawn that did not happen, so nothing
        // writes its deferred lease comment.
        crate::pr_lease_reap::clear_deferred(&self.config.workspace_root, sweep_id);
        if claimed && !self.config.skip_label_flip {
            match role {
                StepRole::Builder => {
                    // No session ran under this step, so nothing in the
                    // worktree is its own; dated now, for the marker probe.
                    if let Err(e) = self.restore_step_claim(item, role, sweep_id, Utc::now()) {
                        log::warn!("Builder spawn failure on #{item}: claim restore failed: {e:#}");
                    }
                    self.note_label_flip(item);
                    self.yield_finished_builder_lease(item, sweep_id, "spawn_failed");
                }
                StepRole::Doctor => {
                    self.reap_step_leases(
                        sweep_id,
                        crate::pr_lease_reap::REASON_LAUNCH_REJECTED,
                        None,
                    );
                }
                _ => {
                    self.reap_step_leases(sweep_id, crate::pr_lease_reap::REASON_SPAWN_FAILED, None)
                }
            }
        }
        let _ = if role.acts_on_pr() {
            self.release_pr_lock_owned(item, sweep_id)
        } else {
            self.release_lock_owned(item, sweep_id)
        };
    }

    /// Record a step whose child was spawned and polled.
    ///
    /// # Errors
    /// A [`StepRefusal`] when the child died in its token-selection preflight;
    /// its claim is undone.
    pub(super) fn finish_step_spawn(
        &mut self,
        prepared: PreparedStep,
        token_name: String,
        runtime: String,
        immediate_preflight_death: Option<&'static str>,
    ) -> Result<DispatchOutcome> {
        let PreparedStep {
            child,
            log_path,
            rejection,
            request,
            sweep_id,
            mut launch,
            claim,
            assignment,
            ci_gate,
            grant_reservation,
            grant_refusal,
            ..
        } = prepared;
        let (item, role) = (request.item, request.role);
        let refusal_reason = if request.cycle_grant.is_some() {
            grant_refusal
        } else {
            (immediate_preflight_death == Some("preflight-token-selection-failed"))
                .then_some("token_selection_failed")
        };
        if let Some(reason) = refusal_reason {
            self.unwind_step_claim(item, role, &sweep_id, true);
            if reason == "token_selection_failed" {
                self.record_role_tick_pool_exhausted(role.role_name());
            }
            let mut refusal = StepRefusal::new(
                reason,
                format!("step preflight refused the launch; see {}", log_path.display()),
            );
            refusal.assignment_id = assignment.as_ref().map(|g| g.assignment_id.as_str().into());
            self.record_step_dispatch(
                &request,
                dispatch_step::RESULT_REFUSED,
                refusal.reason,
                None,
                claim.as_ref(),
                refusal.assignment_id.as_deref(),
                None,
                ci_gate.as_deref(),
                launch.escalation.as_ref(),
            );
            return Err(refusal.into());
        }
        if let Some(reservation) = grant_reservation {
            self.pending_doctor_grants
                .insert(sweep_id.clone(), reservation);
        }
        let pid = child.id();
        crate::runtime_preference::handoff::attach(launch.admission.backstop.take(), pid);
        let pgid = super::dispatch::spawned_leader_pgid(pid);
        let recorded = if role.acts_on_pr() {
            self.record_child_pid_in_pr_lock(item, pid, pgid)
        } else {
            self.record_child_pid_in_lock(
                item,
                pid,
                pgid,
                launch.model.as_deref(),
                launch.effort.as_deref(),
            )
        };
        if let Err(e) = recorded {
            log::warn!(
                "sweep_registry: {role} step {sweep_id}: child pid not recorded in its lock: {e}"
            );
        }
        self.children.insert(sweep_id.clone(), child);
        if let Some(receiver) = rejection {
            self.launch_rejections.insert(sweep_id.clone(), receiver);
        }
        let admitted = launch.admission.admitted.as_ref();
        self.entries.insert(
            sweep_id.clone(),
            SweepInfo {
                sweep_id: sweep_id.clone(),
                kind: request.kind(),
                pid,
                pgid,
                token_name: token_name.clone(),
                runtime,
                runtime_source: admitted.map(|a| a.source.clone()),
                log_path: log_path.clone(),
                idempotency_key: None,
                started_at: Utc::now(),
                state: SweepState::Running,
                latest_phase: None,
                pr_number: None,
                model: launch.model.clone(),
                effort: launch.effort.clone(),
                depends_on: None,
                repo: Some(self.config.workspace_root.display().to_string()),
            },
        );
        if let Some(points) = request.story_points {
            let entries = &self.entries;
            self.step_points.retain(|id, _| entries.contains_key(id));
            self.step_points.insert(sweep_id.clone(), points);
        }
        if let Some(observation) = request.hold_observation {
            let entries = &self.entries;
            self.step_hold_observations
                .retain(|id, _| entries.contains_key(id));
            self.step_hold_observations
                .insert(sweep_id.clone(), observation);
        }
        if let Some(auth) = &request.hold_auth {
            let entries = &self.entries;
            self.step_hold_auth.retain(|id, _| entries.contains_key(id));
            self.step_hold_auth.insert(sweep_id.clone(), auth.clone());
        }
        let runtime = launch.runtime().map(str::to_string);
        // #16802: the escalation the launch was pinned by rides to the step's
        // `loom.sweep` close, like its story points.
        if let Some(escalation) = &launch.escalation {
            let entries = &self.entries;
            self.step_escalations
                .retain(|id, _| entries.contains_key(id));
            self.step_escalations
                .insert(sweep_id.clone(), escalation.clone());
        }
        self.start_step_lease_renewal(item, role, &sweep_id, pid, &log_path, runtime.as_deref());
        self.publish_step_slots();
        self.emit_dispatch(&sweep_id, &launch.admission, None, None);
        self.emit_step_work_started(&sweep_id, item, role);
        // A named account proves the role's pool works again (#11909).
        if token_name != crate::sweep_registry::UNKNOWN_TOKEN_NAME {
            self.clear_role_tick_pool_exhausted(role.role_name());
        }
        let selected = launch
            .admission
            .admitted
            .as_ref()
            .and_then(|a| a.preference.as_ref())
            .and_then(|p| p.model.clone());
        self.record_step_dispatch_with(
            &request,
            dispatch_step::RESULT_SPAWNED,
            "ok",
            Some(&sweep_id),
            claim.as_ref(),
            assignment.as_ref().map(|g| g.assignment_id.as_str()),
            None,
            Some(dispatch_step::StepModels {
                selected: selected.as_deref(),
                // #16148: the --model the dispatch handed over, else the one
                // the native profile launches with.
                launched: launch.model.as_deref().or(launch.profile_model.as_deref()),
                configured: launch.model_configured.as_deref(),
                fallback: launch.model_fallback.as_ref().map(|f| {
                    dispatch_step::StepModelFallback {
                        from: f.from.as_str(),
                        reason: f.reason,
                    }
                }),
            }),
            assignment.as_ref().and_then(|g| g.lineage.as_ref()),
            admitted.map(|a| a.runtime.as_str()),
            launch.effort.as_deref(),
            admitted
                .and_then(|a| a.preference.as_ref())
                .and_then(|p| p.draw.as_deref()),
            ci_gate.as_deref(),
            launch.escalation.as_ref(),
            launch.command.skipped,
        );
        if let Some(grant) = assignment {
            if self.step_ledger.clear_captain(item, role) {
                self.persist_step_ledger();
            }
            crate::fleet_dispatch::worker::note_spawned(
                &self.config.workspace_root,
                &sweep_id,
                grant,
            );
        }
        log::info!(
            "sweep_registry: {role} step {sweep_id} on #{item} spawned (pid {pid}, model {}, \
             timeout {}s, #11906)",
            launch.model.as_deref().unwrap_or("default"),
            step_timeout(&self.config.workspace_root, role).as_secs()
        );
        Ok(DispatchOutcome {
            sweep_id,
            pid,
            token_name,
            log_path,
            was_new: true,
        })
    }

    /// The `loom.dispatch.step` span for one attempt.
    #[allow(clippy::too_many_arguments)]
    fn record_step_dispatch(
        &self,
        request: &StepSpawnRequest,
        result: &str,
        reason: &str,
        sweep_id: Option<&str>,
        claim: Option<&lease::ClaimFacts>,
        assignment_id: Option<&str>,
        captain: Option<&crate::fleet_dispatch::worker::Refusal>,
        ci_gate: Option<&CiGateReading>,
        escalation: Option<&Escalation>,
    ) {
        self.record_step_dispatch_with(
            request,
            result,
            reason,
            sweep_id,
            claim,
            assignment_id,
            captain,
            None,
            None,
            None,
            None,
            None,
            ci_gate,
            escalation,
            reason == UNRESOLVED,
        );
    }

    /// [`Self::record_step_dispatch`] with the selected and launched models
    /// of a spawned step (#12748), plus the runtime and effort the launch
    /// resolves (#14167).
    #[allow(clippy::too_many_arguments)]
    fn record_step_dispatch_with(
        &self,
        request: &StepSpawnRequest,
        result: &str,
        reason: &str,
        sweep_id: Option<&str>,
        claim: Option<&lease::ClaimFacts>,
        assignment_id: Option<&str>,
        captain: Option<&crate::fleet_dispatch::worker::Refusal>,
        models: Option<dispatch_step::StepModels<'_>>,
        lineage: Option<&crate::fleet_dispatch::worker::GrantLineage>,
        runtime: Option<&str>,
        effort: Option<&str>,
        role_draw: Option<&RoleDrawRecord>,
        ci_gate: Option<&CiGateReading>,
        escalation: Option<&Escalation>,
        claude_command_skipped: bool,
    ) {
        dispatch_step::record(
            &self.config.workspace_root,
            &StepDispatch {
                item: request.item,
                role: request.role,
                queue_step: request.queue_step,
                result,
                reason,
                draw_attempt: request.draw_attempt,
                age_source: &request.age_source,
                resumed: request.resumed,
                draw: request.draw,
                story_points: request.story_points,
                sweep_id,
                claim,
                assignment_id,
                lineage,
                captain,
                models,
                runtime,
                effort,
                role_draw,
                claude_command_skipped,
                ci_gate,
                escalation,
            },
        );
    }

    /// Publish this registry's live steps by role, each as its start time and
    /// story points, to `busy_slots` (#11906; the start times feed the age
    /// gauges, #12873, and the points the size gauge, #12957).
    pub(crate) fn publish_step_slots(&self) {
        use crate::observability::ops::busy_slots::{self, LiveStep, LiveSteps};
        let mut running = LiveSteps::new();
        for info in self.entries.values() {
            if let (SweepKind::Step { role, .. }, SweepState::Running) = (&info.kind, &info.state) {
                running.entry(role.role_name()).or_default().push(LiveStep {
                    started_at: info.started_at,
                    points: self.step_points(&info.sweep_id),
                });
            }
        }
        busy_slots::set_steps(&self.config.workspace_root, running);
    }

    /// The story points step `sweep_id` was spawned with (#12957), `None`
    /// when unsized or unknown to this daemon.
    pub(crate) fn step_points(&self, sweep_id: &str) -> Option<u32> {
        self.step_points.get(sweep_id).copied()
    }

    /// The hold digest step `sweep_id` was spawned with (#13029).
    pub(crate) fn step_hold_auth(&self, sweep_id: &str) -> Option<String> {
        self.step_hold_auth.get(sweep_id).cloned()
    }
}

impl SweepRegistry {
    /// The role's resolvers' answer for a step of `role` (module docs). Reads
    /// only the configuration, so it runs with the registry lock released
    /// (the containment preparation, #8787, can call Docker).
    ///
    /// `escalation` (#16802) pins the admission to Codex: a Builder draw on an
    /// issue whose last two GLM-route attempts failed. A launch it cannot
    /// serve is refused [`glm_escalation::WAIT_REASON`], never on Claude.
    #[cfg(test)]
    pub(crate) fn resolve_step_launch(
        config: &SweepRegistryConfig,
        request: &StepSpawnRequest,
        escalation: Option<&Escalation>,
    ) -> std::result::Result<StepLaunch, StepRefusal> {
        Self::resolve_step_relaunch(config, request, escalation, None)
    }

    /// [`Self::resolve_step_launch`] for a launch that may be a rate-limited
    /// step's relaunch (#16601): `relaunch` runs it on the runtime it ran
    /// on, or on the walk's next eligible runtime once that one's budget is
    /// spent, and never in a private-clone session, which cannot see the
    /// worktree the refused launch left its edits in.
    pub(crate) fn resolve_step_relaunch(
        config: &SweepRegistryConfig,
        request: &StepSpawnRequest,
        escalation: Option<&Escalation>,
        relaunch: Option<&RelaunchPlan>,
    ) -> std::result::Result<StepLaunch, StepRefusal> {
        let launch =
            Self::admit_step_launch(config, request, escalation, relaunch).map_err(|refusal| {
                if !request.exclude_runtimes.is_empty()
                    && matches!(
                        refusal.reason,
                        "runtime_rejected" | "no_token_pool" | "pool_exhausted"
                    )
                {
                    StepRefusal::new(
                        crate::step_dispatch::tick::REFUSAL_RUNTIME_EXCLUDED,
                        format!(
                            "no independent runtime for #{} (excluding {}): {}",
                            request.item,
                            request.exclude_runtimes.join(", "),
                            refusal.detail
                        ),
                    )
                } else {
                    refusal
                }
            })?;
        match excluded_runtime_refusal(request, &launch) {
            Some(refusal) => Err(refusal),
            None => Ok(launch),
        }
    }

    fn admit_step_launch(
        config: &SweepRegistryConfig,
        request: &StepSpawnRequest,
        escalation: Option<&Escalation>,
        relaunch: Option<&RelaunchPlan>,
    ) -> std::result::Result<StepLaunch, StepRefusal> {
        use crate::role_runner::model_resolution as models;
        let root = &config.workspace_root;
        let role = request.role;
        let kind = &request.kind();
        let name = role.role_name();
        if config.skip_label_flip {
            // No runtime is admitted here, so only the runtime-independent tiers apply.
            let effort = non_empty(models::resolve_role_runner_effort(root, name).0);
            // Hermetic fixtures install no runtime manifests.
            let model = match role {
                StepRole::Builder => DispatchModel::Autonomous.resolve(config, kind, None),
                _ => non_empty(models::resolve_role_runner_model(root, name).0),
            };
            let (model, model_configured, model_fallback) =
                with_model_fallback(root, kind, role, model);
            return Ok(StepLaunch {
                command: claude_command::ClaudeCommand {
                    resume: Self::step_session_resume(root, request),
                    ..Default::default()
                },
                admission: crate::runtime_preference::DispatchAdmission::none(),
                model,
                effort,
                model_configured,
                model_fallback,
                profile_model: None,
                selection: None,
                escalation: None,
            });
        }
        // #8787: a binding whose only unmet requirement is repository
        // isolation (a Codex Doctor, say) may be admitted on verified
        // private-clone containment, exactly as the role runner admits a role
        // run. The selection the preparer holds is the one the launch uses.
        let hint = match role {
            StepRole::Builder => None,
            _ => Some(models::resolve_role_runner_model(root, name)),
        };
        let (job, issue) = match role {
            StepRole::Builder => (JobKind::Sweep, Some(u64::from(kind.item_number().unwrap_or(0)))),
            _ => (JobKind::Role, None),
        };
        let mut containment = Preparer::new(
            root,
            job,
            issue,
            format!("step-{role}-{}", uuid::Uuid::new_v4()),
            // The account is selected for the model the launch below uses
            // (#12748): the candidate's drawn model when it names one.
            Box::new(move |runtime: &str, drawn: Option<&str>| match &hint {
                None => DispatchModel::Autonomous
                    .resolve_drawn(config, kind, runtime, drawn)
                    .unwrap_or_else(|_| {
                        DispatchModel::Autonomous.resolve_for_runtime(config, kind, Some(runtime))
                    }),
                Some((model, source)) => {
                    let (model, source) = match drawn.filter(|d| !d.trim().is_empty()) {
                        Some(drawn) => (drawn.to_string(), "role-draw".to_string()),
                        None => (model.clone(), source.clone()),
                    };
                    let (model, _) =
                        models::reconcile_unpinned_model_with_runtime(runtime, model, source);
                    non_empty(model)
                }
            }),
        );
        // #16588: a `champion_merge` step whose target requires the host's
        // merge-queue status broker cannot run in a private-clone session —
        // the container mounts neither the workspace's fleet tier, nor the
        // machine policy, nor the registry that resolves it (#8787). Bar
        // containment, so the preference walk falls through to a host-checkout
        // runtime; with none left, the refusal is typed `broker_unavailable`.
        let broker_target = match role {
            StepRole::ChampionMerge => {
                crate::forge_merge_queue::status_route::host_broker_required_target(root)
            }
            _ => None,
        };
        // #16710: a protected merge registers its revert watch with the host
        // daemon, whose control socket no private-clone session mounts. Only
        // that PR's merge step is barred; ordinary merges keep private seats.
        let host_checkout = role == StepRole::ChampionMerge && request.host_checkout;
        if broker_target.is_some() {
            containment.bar_containment(HOST_BROKER_CONTAINMENT_NOTE);
        } else if host_checkout {
            containment.bar_containment(placement::HOST_CHECKOUT_CONTAINMENT_NOTE);
        }
        // #16601: a relaunch must run where the refused session's worktree
        // is, the host checkout. Bar containment, so the walk never offers a
        // private-clone session, which cannot see that worktree — and whose
        // own dirty clone refuses preparation anyway.
        if relaunch.is_some() {
            containment.bar_containment(rate_limit_retry::CONTAINMENT_NOTE);
        }
        let mut preparer = claude_command::StepPreparer {
            config,
            request,
            seats: containment,
            command: Default::default(),
        };
        // #16601: an escalation in force wins over the relaunch's placement.
        let relaunch = relaunch.filter(|_| escalation.is_none());
        let exclusions = launch_exclusions(request, relaunch);
        let statically = crate::runtime_preference::admit_static(
            root,
            name,
            None,
            None,
            None,
            &mut preparer,
            &exclusions,
        );
        let logs = root.join(".loom").join("logs");
        let chosen = crate::role_runner::runtime_preflight::check(
            root,
            &logs,
            name,
            Some(&statically),
            &mut preparer,
            escalation,
            relaunch,
            &exclusions,
            // A step draws attempt 1, never the role tick's count (#17838).
            false,
            &request.required_capabilities,
        )
        .map_err(|outcome| {
            if preparer.command.skipped {
                return StepRefusal::new(
                    UNRESOLVED,
                    format!("Claude cannot resolve /loom:{name} and no eligible runtime launched"),
                );
            }
            if matches!(outcome, crate::role_runner::RoleTickOutcome::PoolExhausted { .. }) {
                log::info!("sweep_registry: the {name} pool is exhausted; steps refused (#11906)");
            }
            let refusal = match &outcome {
                crate::role_runner::RoleTickOutcome::RuntimeRejected(rejection) => {
                    launch_refusal(rejection, broker_target.as_deref(), host_checkout)
                }
                other => refusal_of(other),
            };
            let refusal = refusal.with_seat_unavailable(preparer.seats.seat_unavailable());
            let operator_pinned = crate::runtime_preference::operator_pin(name, None).is_some();
            match escalation
                .filter(|_| glm_escalation::is_codex_wait_unless_pinned(&outcome, operator_pinned))
            {
                // #16802: the one pinned tap could not serve the launch. That
                // is a wait for Codex headroom whatever the walk reported, so
                // it never rides the doubling admission streak.
                Some(escalation) => StepRefusal::new(glm_escalation::WAIT_REASON, refusal.detail)
                    .with_seat_unavailable(refusal.seat_unavailable)
                    .with_escalation(Some(escalation)),
                None => refusal,
            }
        })?;
        let selection = preparer.seats.take().map(|(selection, _)| selection);
        let admitted = match chosen.admitted.map_or(statically, Ok) {
            Ok(admitted) => admitted,
            Err(rejection) => {
                return Err(launch_refusal(&rejection, broker_target.as_deref(), host_checkout)
                    .with_seat_unavailable(preparer.seats.seat_unavailable()));
            }
        };
        let model = match role {
            StepRole::Builder => {
                let drawn = admitted
                    .preference
                    .as_ref()
                    .and_then(|p| p.model.as_deref());
                DispatchModel::Autonomous
                    .resolve_drawn(config, kind, &admitted.runtime, drawn)
                    .map_err(|why| StepRefusal::new("model_runtime_mismatch", why))?
            }
            _ => {
                let drawn = admitted.preference.as_ref().and_then(|p| p.model.clone());
                let (model, source) = match drawn {
                    Some(drawn) => (drawn, "role-draw".to_string()),
                    // #14962: through the launch form, which drops a
                    // *configured-tier* model the admitted native profile's
                    // own model differs from (the profile's model launches
                    // instead of a `profile_selection` refusal); a drawn pin
                    // is forwarded verbatim and keeps its refusal.
                    None => models::resolve_role_runner_model_for_launch(
                        root,
                        name,
                        Some(&admitted.runtime),
                        admitted
                            .preference
                            .as_ref()
                            .and_then(|p| p.model_profile.as_deref()),
                    ),
                };
                let (model, _) =
                    models::reconcile_unpinned_model_with_runtime(&admitted.runtime, model, source);
                if let Some(why) = model_runtime_mismatch(&admitted.runtime, &model) {
                    return Err(StepRefusal::new("model_runtime_mismatch", why));
                }
                non_empty(model)
            }
        };
        // Selection-time fallback (#13873): applied AFTER the mismatch
        // refusal above, on the final accepted model — a wrong *stated*
        // intent must keep its refusal; only a class-exhausted pool falls a
        // launch back a rung. Re-resolved on every spawn, so nothing is
        // sticky. The runtime-mismatch check already passed for the
        // configured model, and a Claude-shaped chain rung cannot mismatch a
        // runtime the configured Claude-shaped model fit.
        let (model, model_configured, model_fallback) =
            with_model_fallback(root, kind, role, model);
        let selection = if selection.is_none()
            && preparer.command.resume.is_none()
            && admitted.runtime == "codex"
            && crate::runtime_preference::codex_guard::guarded(name)
            && crate::role_runner::runtime_preflight::codex_pool_is_the_wall(root, &admitted)
        {
            Some(
                crate::tokens_pool::private_workspace::dispatch::Selection::guarded_shared_step(
                    root,
                    name,
                    model.as_deref(),
                )
                .map_err(|error| {
                    let seat_unavailable =
                        error.is::<crate::tokens_pool::health::NoHealthyAccountError>();
                    // #16802: an escalated draw's missing Codex seat is the
                    // wait for headroom, not a pool exhaustion of the role.
                    match escalation.filter(|_| {
                        admitted
                            .preference
                            .as_ref()
                            .is_some_and(|p| p.escalation.is_some())
                    }) {
                        Some(escalation) => StepRefusal::new(glm_escalation::WAIT_REASON, error)
                            .with_seat_unavailable(seat_unavailable)
                            .with_escalation(Some(escalation)),
                        None => StepRefusal::new("pool_exhausted", error)
                            .with_seat_unavailable(seat_unavailable),
                    }
                })?,
            )
        } else {
            selection
        };
        // #14017: effort is resolved once the runtime is admitted, so a
        // `roleEfforts.<role>@<runtime>` entry and the Codex default can apply.
        // #14963: resolved through the launch form, which drops an
        // *unqualified* effort the admitted native profile's `allowedEfforts`
        // does not include (the profile's own effort launches instead of a
        // `profile_selection` refusal); a runtime-qualified pin is forwarded
        // verbatim and keeps its refusal.
        let effort = non_empty(
            models::resolve_role_runner_effort_for_launch(
                root,
                name,
                Some(&admitted.runtime),
                admitted
                    .preference
                    .as_ref()
                    .and_then(|p| p.model_profile.as_deref()),
                // #15205: the post-fallback model `select` will see.
                model.as_deref(),
            )
            .0,
        );
        // #16148: a native launch's model is its profile's, which the harness
        // adds as its own --model; resolved here on the launcher's lookup so the
        // step span can name it before any child span exists.
        let profile_model = crate::worker_spawn::is_native(&admitted.runtime)
            .then(|| {
                crate::worker_spawn::profiles::launch_model(
                    &admitted.runtime,
                    admitted
                        .preference
                        .as_ref()
                        .and_then(|p| p.model_profile.as_deref()),
                    model.as_deref(),
                    &crate::config_resolver::resolve_effective_config(root),
                )
            })
            .flatten();
        // An operator pin outranks the escalation: a launch it decided ran
        // on the pinned runtime, and was not escalated.
        let escalation = admitted
            .preference
            .as_ref()
            .and_then(|p| p.escalation.as_deref())
            .cloned();
        preparer.command.resume = preparer
            .command
            .resume
            .filter(|r| r.runtime == admitted.runtime);
        Ok(StepLaunch {
            command: preparer.command,
            admission: crate::runtime_preference::DispatchAdmission {
                admitted: Some(admitted),
                backstop: chosen.backstop,
            },
            model,
            effort,
            model_configured,
            model_fallback,
            profile_model,
            selection,
            escalation,
        })
    }
}

/// Apply the selection-time model fallback (#13873) to a resolved launch
/// model: `(launched, configured, fallback)`.
fn with_model_fallback(
    root: &Path,
    kind: &SweepKind,
    role: StepRole,
    model: Option<String>,
) -> (
    Option<String>,
    Option<String>,
    Option<crate::sweep_registry::model_fallback::ModelFallbackDecision>,
) {
    let Some(configured) = model else {
        return (None, None, None);
    };
    let effective = crate::sweep_registry::model_fallback::effective_model(root, &configured);
    // In-flight fallback (#13905): a predecessor killed by a model limit
    // steps this launch down one rung, over whatever selection resolved.
    let stepped_down = kind.item_number().and_then(|item| {
        crate::sweep_registry::model_limit_kill::step_down(
            root,
            item,
            role.role_name(),
            &effective.model,
            &effective.configured,
        )
    });
    if let Some((model, decision)) = stepped_down {
        let configured = (!effective.configured.is_empty()).then_some(effective.configured);
        return (Some(model), configured, Some(decision));
    }
    let configured = (!effective.configured.is_empty()).then_some(effective.configured);
    (non_empty(effective.model), configured, effective.fallback)
}

/// The step-only environment of a step child (called from
/// `spawn_child_process_for`): the lease file its won PR leases are listed
/// in, so a timed-out step's leases are reaped (#11931); the daemon's lease
/// host id (`LOOM_LEASE_HOST_ID`), so its pre-taken lease is the session's own
/// wherever the session runs; its pick journal
/// (#11877's capture), the service tier for its admitted runtime, the
/// curation provenance the role runner gives Curator children, and the
/// broker-required declaration a `champion_merge` step's target may carry
/// (#16588).
pub(crate) fn apply_step_env(
    cmd: &mut Command,
    root: &Path,
    sweep_id: &str,
    role: StepRole,
    model: Option<&str>,
    runtime: Option<&str>,
) {
    cmd.env(
        crate::pr_lease_reap::LEASE_FILE_ENV,
        crate::pr_lease_reap::path_for(root, sweep_id),
    );
    // The lease's owner is role, host and sweep. A session in a container
    // (Codex) has its own hostname, so without the daemon's host id pinned
    // it would read the daemon's pre-taken lease as a peer's (#11906). The pin
    // is lease-only: `LOOM_HOST_ID` is also the telemetry `host.id` tier, and
    // setting it here would split the host's identity (#11530).
    cmd.env(
        crate::host_identity::LEASE_HOST_ID_ENV,
        crate::host_identity::lease_host_identity(),
    );
    crate::observability::pick_journal::attach_step(cmd, root, sweep_id);
    // The admitted runtime can differ from the configured preference. Leave
    // an inherited tier in place when there is no matching configuration.
    if let Some((tier, _)) = runtime.and_then(|runtime| {
        crate::role_runner::resolve_role_runner_service_tier_for_runtime(
            root,
            role.role_name(),
            Some(runtime),
        )
    }) {
        cmd.env("LOOM_SERVICE_TIER", tier);
    }
    if role == StepRole::Curator {
        cmd.env("LOOM_CURATION_MODEL", model.filter(|m| !m.is_empty()).unwrap_or("unknown"))
            .env("LOOM_CURATION_RUNTIME", runtime.unwrap_or("unknown"));
    } else {
        cmd.env_remove("LOOM_CURATION_MODEL")
            .env_remove("LOOM_CURATION_RUNTIME");
    }
    // #16588: a `champion_merge` step whose target requires the host's status
    // broker carries that fact — the slug alone — into its session, so a
    // checkout that cannot see the host's registry, fleet tier or policy
    // refuses before any grant instead of selecting the direct writer.
    let broker_required = if role == StepRole::ChampionMerge {
        status_route::host_broker_required_target(root)
    } else {
        None
    };
    match broker_required {
        Some(target) => {
            cmd.env(status_route::BROKER_REQUIRED_ENV, target);
        }
        None => {
            cmd.env_remove(status_route::BROKER_REQUIRED_ENV);
        }
    }
}

#[cfg(test)]
#[path = "step_spawn/tests.rs"]
mod tests;
