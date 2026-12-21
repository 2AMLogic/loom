//! The production step tick (#11909): the work-finder loop's dispatch call.
//!
//! The loop computes the cap (the operator's `maxConcurrent`, #12406), the
//! holds and the build back-off, and hands them here.
//! This module reads each workspace's items ([`super::gather`]), weighs them
//! with the registry's live state (step cooldowns, the Champion ladder, the
//! exhausted role pools), runs [`super::tick::run`] with the registries'
//! step spawn, and returns the [`TickReport`] every tick consumer (the tick
//! line, the summary, the dispatch plan, `pick.decision`) reads.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::gather_budget::{
    deadline_passed, millis, GatherWalk, SpawnParts, Starvation, TickPasses, TickPhases,
    GUARANTEED_FLOOR,
};
use super::item_draw::{weigh, Exclusion, ItemWeights, PoolKnobs, WeighContext};
use super::stage_entry::{default_cache_path, StageEntryProvider, DEFAULT_EVENTS_BUDGET};
use super::tick::{self, SeedBase, SpawnResult, StepSpawner, StepTickLimits, StepWorkspace};
use crate::forge_bucket_book::{self, BucketKey};
use crate::step_role::StepRole;
use crate::sweep_registry::step_spawn::{StepRefusal, StepSpawnRequest, StepSpawnTimings};
use crate::sweep_registry::SweepRegistry;
use crate::telemetry::ops::{MetricName, MetricPoint};
use crate::work_finder::halt_cause::HaltCause;
use crate::work_finder::step_item::{Lane, Step};
use crate::work_finder::{RedMainLane, RegistryDispatcher, TickReport};
use crate::workspace_pool::WorkspacePool;

/// What the loop computed for this tick, per root and for the host.
pub struct TickInputs<'a> {
    pub pool: &'a WorkspacePool,
    pub roots: &'a [PathBuf],
    /// Roster weights, parallel to `roots`.
    pub weights: &'a [u32],
    pub halted: &'a [bool],
    pub halt_causes: &'a [Option<HaltCause>],
    pub lanes: &'a [RedMainLane],
    /// The build back-off is engaged, per root.
    pub build_backoff: &'a [bool],
    /// The cap: the operator's `maxConcurrent` (#12406).
    pub max_concurrent: usize,
    /// The tick's wall-clock deadline (#12074): past it, no further repo is
    /// gathered. `None`: gather every repo.
    pub deadline: Option<Instant>,
    /// How many repos the gather lists at once (#12256,
    /// `autonomous.workFinder.gatherConcurrency`); `1` is serial.
    pub gather_concurrency: usize,
    /// How many spawns, each in a different repo, the draw runs at once
    /// (#12298, `autonomous.workFinder.spawnConcurrency`); `1` is serial.
    pub spawn_concurrency: usize,
    /// The discovery tier chain that builds the tick's snapshot (#12311,
    /// `forge.mirror.discovery`).
    pub discovery: crate::discovery::Chain,
    /// Called once the tick's listings are weighed and before its first
    /// spawn, with the report as the draw then sees it (#14560): the loop
    /// publishes the queue count from it, so a long spawn phase (claims,
    /// containment, launches) cannot age the count.
    pub on_listed: Option<&'a (dyn Fn(TickReport) + Sync)>,
}

/// What a workspace's listing said beyond its items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListingState {
    /// The open-PR listing answered.
    pub pulls_complete: bool,
    /// The items are the last good listing, not this tick's.
    pub stale_listing: bool,
    /// The repo is held red and admits only its red-main fixes.
    pub fixes_only: bool,
}

/// Shape one listed workspace's pool before the draw. Pure.
///
/// - This host's and the peers' live claims leave it (B1, M5).
/// - A Builder claim is a blind label flip: no Builder step when the open-PR
///   listing failed (a branch-only PR is invisible) or the items are the
///   last good listing, not this tick's.
/// - A red repo held for its fixes keeps its red-main fixes and every step
///   that adds no code to a red `main`: Builder and `ChampionMerge` run only
///   for a red-main fix, so a fix PR can still be reviewed and repaired.
///
/// Returns how many Builder steps the listing held (#12025): the step path
/// fails closed on a listing it cannot vouch for, and never falls back to a
/// per-item open-PR probe.
pub fn shape_pool(
    weighing: &mut super::item_draw::Weighing,
    claims: &crate::sweep_registry::step_spawn::draw_claims::DrawClaims,
    listing: ListingState,
) -> usize {
    tick::exclude_claimed(weighing, claims);
    let held = if !listing.pulls_complete || listing.stale_listing {
        tick::exclude_builders(weighing)
    } else {
        0
    };
    if listing.fixes_only {
        weighing.exclude_where(Exclusion::RedMainOnly, |c| {
            c.item.lane != Lane::RedMain && matches!(c.step, Step::Builder | Step::ChampionMerge)
        });
    }
    held
}

/// Probe the installed helper once for this workspace's remaining Builders.
/// A repair takes effect at the next draw. Spawn checks again before claiming.
pub(super) fn exclude_incompatible_builders(
    weighing: &mut super::item_draw::Weighing,
    registry: &Mutex<SweepRegistry>,
) {
    if !weighing.pool.iter().any(|c| c.step == Step::Builder) {
        return;
    }
    let config = lock(registry).config().clone();
    if let Err(err) = config.check_builder_worktree() {
        let held =
            weighing.exclude_where(Exclusion::InstallIncompatible, |c| c.step == Step::Builder);
        log::warn!("work_finder: {held} Builder step(s) excluded from the draw: {err}");
    }
}

/// Record on `report` what workspace `idx`'s listings cost this tick
/// (#12025): a failed item listing is a listing failure with its error
/// kind; items read from the last good listing are an incomplete listing;
/// Builder steps held because a listing could not vouch for them are one
/// `forge_listing` error, so `loom.dispatch.error_kind` names why the repo
/// drew no Builder step. Pure.
pub fn note_listing(
    report: &mut TickReport,
    idx: usize,
    failed: Option<&anyhow::Error>,
    listing: Option<ListingState>,
    builders_held: usize,
) {
    if let Some(e) = failed {
        report.note_listing_failure(idx, e);
    }
    if let Some(listing) = listing {
        report.note_listing(idx, !listing.stale_listing);
    }
    if builders_held > 0 {
        report.note_error(crate::work_finder::DispatchErrorKind::ForgeListing);
    }
}

/// The pre-draw report handed to [`TickInputs::on_listed`] (#14560): `listed`
/// as the draw sees it before its first spawn, with what the completion
/// report learns only after the draw — the listing notes, the deadline-
/// skipped repos (#15182) and the holds. A row no draw has reached keeps no
/// disposition: it is the pool as listed, and the publisher reads it as
/// ready. Pure over its inputs.
fn listed_report(
    mut listed: TickReport,
    notes: &[(usize, Option<anyhow::Error>, Option<ListingState>, usize)],
    deadline_skipped: &[usize],
    input: &TickInputs<'_>,
) -> TickReport {
    for (idx, failed, listing, held) in notes {
        note_listing(&mut listed, *idx, failed.as_ref(), *listing, *held);
    }
    for idx in deadline_skipped {
        listed.note_listing(*idx, false);
    }
    listed.note_halts(input.halted, Some(input.halt_causes), input.roots.len());
    listed
}

/// The `loom.step.actionable{repo}` point of a workspace: its drawable
/// depth after [`shape_pool`]. `None` for a workspace this tick did not list
/// (`weighing` is `None`): absent, never a measured 0. Pure.
#[must_use]
pub fn actionable_point(
    repo: &str,
    weighing: Option<&super::item_draw::Weighing>,
) -> Option<MetricPoint> {
    let w = weighing?;
    Some(
        MetricPoint::int(
            MetricName::StepActionable,
            i64::try_from(w.pool.len()).unwrap_or(i64::MAX),
        )
        .label("repo", repo.to_string()),
    )
}

/// The step tick's state across ticks: the stage-entry provider's cache,
/// and where the next gather starts (#12074).
pub struct StepDriver {
    discovery: crate::discovery::Discovery,
    provider: StageEntryProvider,
    next_start: usize,
    starvation: Starvation,
    /// The host's capacity-driven work requests to the fleet-dispatch captain
    /// (#12817), made on first use; idle while fleet mode is off.
    requests: Option<crate::fleet_dispatch::request::Loop>,
    /// Reports stale-draw claim refusals to the mirror (#12318).
    recheck: crate::discovery::recheck::Shared,
    /// The Champion merge ladder's last word on each PR it kept out of the
    /// pool or let back in, by `(repo, PR)` (#16798): a line is logged when
    /// that word changes, then the PR stays quiet.
    champion_gates: HashMap<(String, u32), String>,
}

impl Default for StepDriver {
    fn default() -> Self {
        Self {
            discovery: crate::discovery::Discovery::default(),
            provider: StageEntryProvider::load(default_cache_path(), DEFAULT_EVENTS_BUDGET),
            next_start: 0,
            starvation: Starvation::default(),
            requests: None,
            recheck: crate::discovery::recheck::Shared::default(),
            champion_gates: HashMap::new(),
        }
    }
}

/// The registries' step spawn, with the lock released around containment,
/// the pre-claim and the account-selection poll
/// ([`SweepRegistry::spawn_step_unlocked`]). A round's spawns, one per repo,
/// run on up to `concurrency` threads (#12298).
struct RegistrySpawner {
    registries: Vec<Arc<Mutex<SweepRegistry>>>,
    roots: Vec<PathBuf>,
    /// Wall time spent inside spawns this tick (#12256).
    spent: Duration,
    attempts: usize,
    /// How many of a round's spawns run at once (#12298).
    concurrency: usize,
    /// Where the spawns' time went, summed over attempts (#12298).
    parts: StepSpawnTimings,
    /// Mirror mode only (`forge.mirror.discovery = worklist`, #12318).
    recheck: Option<crate::discovery::recheck::Shared>,
    /// Evidence captured before applying the per-route draw gate.
    writer_holds_before_draw: HashMap<BucketKey, i64>,
    /// Previously exhausted roles the draw let through on this tick, by workspace.
    retried_roles: HashMap<usize, BTreeSet<String>>,
}

fn refusal_reason(e: &anyhow::Error) -> String {
    e.downcast_ref::<StepRefusal>()
        .map_or_else(|| "spawn_failed".to_string(), |r| r.reason.to_string())
}

impl StepSpawner for RegistrySpawner {
    fn held(&mut self) -> Option<&'static str> {
        let now = Utc::now();
        crate::rate_limit_breaker::global()
            .is_some_and(|rl| rl.skip_if_suppressed("work_finder", now))
            .then_some("rate_limit_breaker")
    }

    fn spawn(&mut self, idx: usize, request: &StepSpawnRequest) -> SpawnResult {
        let started = Instant::now();
        let (result, parts) = self.spawn_one(idx, request, self.concurrency > 1);
        self.spent += started.elapsed();
        self.attempts += 1;
        self.parts.add(&parts);
        result
    }

    fn spawn_batch(&mut self, batch: &[(usize, StepSpawnRequest)]) -> Vec<SpawnResult> {
        if self.concurrency <= 1 || batch.len() <= 1 {
            return batch
                .iter()
                .map(|(idx, request)| self.spawn(*idx, request))
                .collect();
        }
        // Each worker carries the trace parent and the runtime context, as
        // the gather's do; the draw's reads run outside the tick deadline,
        // so the (suspended) read scope goes along as it is.
        let started = Instant::now();
        let read_scope = crate::gh_invocation::read_deadline::snapshot();
        let parent = crate::gh_invocation::telemetry::thread_parent();
        let runtime = tokio::runtime::Handle::try_current().ok();
        let this = &*self;
        let answered = super::gather_budget::run_ordered(
            batch.to_vec(),
            self.concurrency,
            || {
                (
                    crate::gh_invocation::read_deadline::install(read_scope),
                    crate::gh_invocation::telemetry::enter_parent(parent.clone()),
                    runtime.as_ref().map(tokio::runtime::Handle::enter),
                )
            },
            |_, (idx, request)| Some(this.spawn_one(idx, &request, true)),
        );
        self.spent += started.elapsed();
        self.attempts += batch.len();
        // `run_ordered` answers in batch order; a missing answer (a worker
        // that panicked) is a failed spawn.
        let mut results = vec![None; batch.len()];
        for (pos, (result, parts)) in answered {
            self.parts.add(&parts);
            if let Some(slot) = results.get_mut(pos) {
                *slot = Some(result);
            }
        }
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| SpawnResult::Refused("spawn_failed".to_string())))
            .collect()
    }
}

impl RegistrySpawner {
    /// A refusal that means the drawn snapshot was stale tells the mirror to
    /// re-read the item (#12318). The only call site of the recheck.
    fn report_stale_draw(&self, idx: usize, item: u32, e: &anyhow::Error) {
        let (Some(recheck), Some(refusal)) = (&self.recheck, e.downcast_ref::<StepRefusal>())
        else {
            return;
        };
        let Some(repo) = self
            .roots
            .get(idx)
            .and_then(|root| crate::forge_mirror::resolve_repo(Some(root), None))
        else {
            return;
        };
        recheck.report(&repo, item, refusal.reason, &refusal.detail);
    }

    /// One spawn. `host_gate`: the tick runs spawns concurrently, so the
    /// launch keeps the host-wide stagger gap (#3887, #12298); a serial
    /// tick (`spawnConcurrency` 1) launches exactly as before.
    fn spawn_one(
        &self,
        idx: usize,
        request: &StepSpawnRequest,
        host_gate: bool,
    ) -> (SpawnResult, StepSpawnTimings) {
        let mut parts = StepSpawnTimings::default();
        let Some(registry) = self.registries.get(idx) else {
            return (SpawnResult::Refused("spawn_failed".to_string()), parts);
        };
        let result = match SweepRegistry::spawn_step_unlocked_timed(
            registry, request, &mut parts, host_gate,
        ) {
            Ok(_) => SpawnResult::Spawned,
            Err(e) => {
                let reason = refusal_reason(&e);
                if let Some(secs) = e
                    .downcast_ref::<StepRefusal>()
                    .filter(|r| {
                        r.reason == super::tick::REFUSAL_CAPTAIN_COOLDOWN
                            || r.reason == super::tick::REFUSAL_SKIPPED_UNCHANGED
                    })
                    .and_then(|r| r.hold_secs)
                {
                    lock(registry).arm_captain_hold(
                        request.item,
                        request.role,
                        secs,
                        request.inputs.as_ref(),
                    );
                }
                // #13746: a confirmed writer rate limit arms its route hold,
                // so the next tick's candidates wait before the draw until
                // the reset instead of drawing and being refused again.
                if let Some(limited) = e
                    .downcast_ref::<StepRefusal>()
                    .and_then(|r| r.writer_limit.as_deref())
                {
                    let now = Utc::now().timestamp();
                    if let Some(key) = limited.hold_key() {
                        let before = self.writer_holds_before_draw.get(&key).copied();
                        if let Some(reset) =
                            forge_bucket_book::note_missed_writer_hold(&key, before, now)
                        {
                            let until = chrono::DateTime::from_timestamp(reset, 0).map_or_else(
                                || reset.to_string(),
                                |at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                            );
                            log::warn!(
                                "work_finder: writer hold armed (account {} owner {} installation {}) \
                                 until {until} but a draw was refused by that writer (#14559)",
                                key.account, key.owner, key.installation,
                            );
                        }
                    }
                    if limited.arm_hold(now) {
                        // #14559: name the armed key so a later missed-hold
                        // warning can be correlated with this arm.
                        log::warn!(
                            "work_finder: writer {} route held until {} (account {} owner {} \
                             installation {}) (#13746)",
                            limited.stage.as_str(),
                            limited
                                .reset_utc()
                                .map_or_else(|| "unconfirmed".to_string(), |at| at.to_string()),
                            limited.account.as_deref().unwrap_or("-"),
                            limited.owner.as_deref().unwrap_or("-"),
                            limited.installation.as_deref().unwrap_or("-")
                        );
                    }
                }
                if let Some(root) = self.roots.get(idx) {
                    super::step_end::record_refusal(
                        root,
                        registry,
                        request,
                        e.downcast_ref::<StepRefusal>(),
                        self.retried_roles
                            .get(&idx)
                            .is_some_and(|roles| roles.contains(request.role.role_name())),
                    );
                }
                self.report_stale_draw(idx, request.item, &e);
                SpawnResult::Refused(reason)
            }
        };
        (result, parts)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Split marked roles into those still excluded and those allowed to retry.
/// Probe once outside the registry lock. If launch then refuses a retry,
/// the spawner uses the second set to cool the item without probing again.
pub(crate) fn probe_exhausted_roles(
    root: &Path,
    registry: &Mutex<SweepRegistry>,
    now: chrono::DateTime<Utc>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    use crate::role_runner::runtime_preflight::codex_pool_state_for;
    use crate::runtime_preference::{
        resolve_runtime_for, sandbox_hold, Decision, DispatchContext, Intent,
    };
    use crate::tokens_pool::codex_hooks::is_private_clone;

    let marked = lock(registry).pool_exhausted_roles(now);
    let at = u64::try_from(now.timestamp()).unwrap_or(0);
    let probe = DispatchContext {
        intent: Intent::Probe,
        role_tick: true,
        ..Default::default()
    };
    // Private-account health is shared by this workspace's mutable roles.
    // Their draw tables, active attempts and operator pins are role-specific.
    let private_codex_available = std::cell::OnceCell::new();
    marked.into_iter().partition(|role| {
        let Ok(Decision::Preference { resolution, .. }) =
            resolve_runtime_for(root, role, None, at, probe)
        else {
            return true;
        };
        let may_launch = resolution.chosen.is_some()
            || (resolution.any_containment_liftable_skip()
                && *private_codex_available.get_or_init(|| {
                    sandbox_hold::active("codex", at).is_none()
                        && codex_pool_state_for(root, at, false, is_private_clone).spawnable > 0
                }));
        !may_launch
    })
}

/// One repo the tick lists (#12256), set aside by the serial first pass.
struct GatherJob {
    idx: usize,
    fixes_only: bool,
    repo: String,
    weight: u32,
    pool_exhausted_roles: BTreeSet<String>,
    /// Starved for several ticks: the starvation count restarts after this
    /// tick (it no longer buys the writer: reads never use it, #12394).
    escalated: bool,
}

/// The forge half of one repo's gather, on whichever worker took it: the
/// repo's own read guard (the guaranteed floor), then [`super::gather::list`].
fn list_one(
    input: &TickInputs<'_>,
    registry: &Arc<Mutex<SweepRegistry>>,
    idx: usize,
    guaranteed: bool,
    snapshot: &crate::discovery::TickSnapshot,
    held_capabilities: &BTreeSet<String>,
) -> anyhow::Result<Option<super::gather::Listed>> {
    let root = &input.roots[idx];
    // The repo a tick always gathers gets a real read budget, even past the
    // deadline (#12074).
    let _floor = guaranteed
        .then(|| crate::gh_invocation::read_deadline::at_least(Instant::now() + GUARANTEED_FLOOR));
    let lane = input.lanes.get(idx).copied().unwrap_or_default();
    let red = |fixes: Vec<crate::work_finder::WorkItem>| {
        let mut fixes = fixes;
        let mut dispatcher = RegistryDispatcher::new(registry.clone());
        crate::work_finder::main_red_fix::evaluate(lane, &mut fixes, &mut dispatcher)
    };
    super::gather::list(root, registry, snapshot, red, held_capabilities)
}

pub(crate) fn occupancy(registry: &Arc<Mutex<SweepRegistry>>) -> usize {
    // A poisoned lock still holds the real claims; recover rather than report 0.
    let mut reg = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reg.reap_liveness();
    reg.occupied_issues().len()
}

/// Exclusions are known after shaping. For an off-head rung, the final
/// queue row tells us whether Champion actually ran or which gate refused it.
#[derive(Default)]
struct ChampionGates {
    messages: HashMap<u32, String>,
    lifted_heads: HashMap<u32, String>,
}

impl ChampionGates {
    fn from_weighing(
        now: DateTime<Utc>,
        gathered: &super::gather::Gathered,
        cooldowns: &super::outcome_ledger::StepCooldowns,
        weighing: &super::item_draw::Weighing,
    ) -> Self {
        use crate::work_finder::step_item::ItemState;

        let head_of = |pr: u32| gathered.heads.get(&pr).map_or("unknown", String::as_str);
        let mut messages = HashMap::new();
        for e in &weighing.excluded_items {
            let Some(pr) = e.item.pr else { continue };
            // A classifier pass has no step or target, but still names the PR.
            let champion = match e.item.step() {
                Some(step) => StepRole::from(step) == StepRole::ChampionMerge,
                None if e.item.state == ItemState::SharedPr => false,
                None => {
                    matches!(e.item.state, ItemState::Approved | ItemState::Held)
                        || gathered.reevals.contains_key(&pr)
                }
            };
            if !champion {
                continue;
            }
            let reason = if e.exclusion == Exclusion::CoolingDown {
                let cause = match cooldowns.cause(pr, StepRole::ChampionMerge) {
                    Some(cause) => format!("{} cooldown", cause.as_str()),
                    None => gathered
                        .reevals
                        .get(&pr)
                        .filter(|r| {
                            r.binds_at(gathered.heads.get(&pr).map(String::as_str))
                                && Some(r.due_at(now)) == e.gate_until
                        })
                        .map_or_else(
                            || "cooldown".into(),
                            |r| format!("re-evaluation ladder rung {}", r.rung),
                        ),
                };
                match e.gate_until {
                    Some(until) => format!(
                        "{cause} holds until {}",
                        until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    ),
                    None => cause,
                }
            } else {
                e.exclusion.as_str().to_owned()
            };
            messages.insert(
                pr,
                format!("champion_merge not drawn at head {}: {reason} (#16798)", head_of(pr)),
            );
        }
        let lifted_heads = gathered
            .reevals
            .iter()
            .filter_map(|(&pr, rung)| {
                let head = gathered.heads.get(&pr)?;
                (!rung.binds_at(Some(head))).then(|| (pr, head.clone()))
            })
            .collect();
        Self {
            messages,
            lifted_heads,
        }
    }

    fn finish_draw(
        &mut self,
        pr: u32,
        disposition: crate::types::QueueDisposition,
        detail: Option<&str>,
    ) {
        let Some(head) = self.lifted_heads.remove(&pr) else {
            return;
        };
        let message = if disposition == crate::types::QueueDisposition::Dispatched {
            format!(
                "champion_merge dispatched at head {head} after the previous rung lifted (#16798)"
            )
        } else {
            let reason = detail.unwrap_or_else(|| disposition.as_str());
            format!("champion_merge deferred at head {head}: {reason} (#16798)")
        };
        self.messages.insert(pr, message);
    }
}

impl StepDriver {
    /// Publish one message per PR when its final decision changes.
    fn note_champion_gate(
        &mut self,
        repo: &str,
        gates: ChampionGates,
        mut emit: impl FnMut(u32, &str),
    ) {
        self.champion_gates
            .retain(|(slug, pr), _| slug != repo || gates.messages.contains_key(pr));
        for (pr, gate) in gates.messages {
            let key = (repo.to_string(), pr);
            if self.champion_gates.get(&key) != Some(&gate) {
                emit(pr, &gate);
                self.champion_gates.insert(key, gate);
            }
        }
    }

    /// Report this tick's capacity to the work-request loop and, when it is
    /// due, ask the captain for items (#12817). The loop's own schedule
    /// decides whether a request goes out (capacity-driven, backed off on
    /// empty answers), so most ticks send nothing. What the captain offers is
    /// kept for the spawn's claim ([`worker::offer`]) and returned for the
    /// tick to draw through its gates first.
    fn request_work(
        &mut self,
        root: Option<&PathBuf>,
        free_slots: usize,
        roles_ok: &[String],
    ) -> Vec<tick::Offer> {
        let Some(root) = root else {
            return Vec::new();
        };
        let requests = self
            .requests
            .get_or_insert_with(|| crate::fleet_dispatch::request::Loop::start(root));
        requests.note_capacity(u32::try_from(free_slots).unwrap_or(u32::MAX), roles_ok);
        let step = requests.step(root);
        crate::fleet_dispatch::worker::offer(&step.candidates);
        step.candidates
            .iter()
            .filter_map(|c| {
                Some(tick::Offer {
                    repo: c.repo.clone(),
                    item: u32::try_from(c.item).ok()?,
                    role: c.step,
                })
            })
            .collect()
    }

    /// Run one step tick (module docs). Its forge reads and spawns block, so
    /// on the daemon's multi-thread runtime it runs under `block_in_place`
    /// rather than stalling a worker.
    pub fn tick(&mut self, input: &TickInputs<'_>) -> TickReport {
        crate::sweep_registry::step_spawn::blocking(|| self.tick_blocking(input))
    }

    fn tick_blocking(&mut self, input: &TickInputs<'_>) -> TickReport {
        let now = Utc::now();
        self.provider.begin_tick();
        // Ratification reviewer lane (#13707): step dispatch never reaches the
        // champion role tick that ticks it, so tick it here (throttled).
        crate::role_runner::ratification_lane::spawn_step_ticks(input.roots);
        let registries: Vec<_> = input
            .roots
            .iter()
            .map(|r| input.pool.get_or_provision(r))
            .collect();
        let occupied: Vec<usize> = registries.iter().map(occupancy).collect();
        let held_capabilities = crate::capability::held_capabilities();
        let mut workspaces = Vec::new();
        let mut champion_gates = HashMap::new();
        // Per workspace: (idx, failed listing, listing state, Builders held).
        let mut notes: Vec<(usize, Option<anyhow::Error>, Option<ListingState>, usize)> =
            Vec::new();
        // `loom.step.actionable{repo}`: the drawable depth the stalled and
        // idle alerts key on. Absent, never 0, for a repo not listed.
        let mut actionable = Vec::new();
        // `eta.dispatch_state` (#12918): each listed workspace's ladder
        // markers by item number, kept only when the fact is on.
        let journal_state = crate::observability::dispatch_state::enabled();
        let mut reevals: HashMap<usize, HashMap<u32, super::reeval_ladder::Reeval>> =
            HashMap::new();
        // #12074: walk from where the last truncated tick stopped; past the
        // deadline, gather no further repo.
        let walk = Mutex::new(GatherWalk::new(input.roots.len(), self.next_start, Instant::now()));
        let order: Vec<usize> = lock(&walk).order().collect();
        // Pass 1, serial and local: settle each repo's ended steps (so the
        // cooldowns they arm hold for this draw) and set the held repos aside.
        let mut jobs: Vec<GatherJob> = Vec::new();
        let mut retried_roles = HashMap::new();
        for idx in order {
            let root = &input.roots[idx];
            super::step_end::settle(root, &registries[idx]);
            let halted = input.halted.get(idx).copied().unwrap_or(false);
            let lane = input.lanes.get(idx).copied().unwrap_or_default();
            let fixes_only = halted && lane.admits_fixes_while_halted();
            let repo = crate::observability::pick_decision::repo_label(root);
            let weight = input.weights.get(idx).copied().unwrap_or(0);
            if halted && !fixes_only {
                // Not listed: no `loom.step.actionable` point, never a 0.
                actionable.extend(actionable_point(&repo, None));
                workspaces.push(StepWorkspace {
                    idx,
                    repo,
                    weight,
                    in_flight: 0,
                    weighing: super::item_draw::Weighing {
                        pool: Vec::new(),
                        excluded: Default::default(),
                        excluded_items: Vec::new(),
                        demotions: Vec::new(),
                    },
                    halted: true,
                    created_at: Default::default(),
                    merge_slots: 0,
                    merge_concurrency: 0,
                    merge_eligible: 0,
                    merges_in_flight: 0,
                    writer_hold: None,
                });
                continue;
            }
            let (pool_exhausted_roles, retried) =
                probe_exhausted_roles(root, &registries[idx], now);
            if !retried.is_empty() {
                retried_roles.insert(idx, retried);
            }
            jobs.push(GatherJob {
                idx,
                fixes_only,
                repo,
                weight,
                pool_exhausted_roles,
                escalated: self.starvation.escalate(root),
            });
        }
        // A host can offer a role when at least one participating workspace
        // has no active exhaustion for it. Listing failures and truncation do
        // not change those local pool facts.
        let host_roles = if let Some((first, rest)) = jobs.split_first() {
            let mut exhausted_everywhere = first.pool_exhausted_roles.clone();
            for job in rest {
                exhausted_everywhere.retain(|role| job.pool_exhausted_roles.contains(role));
            }
            crate::fleet_dispatch::worker::roles_ok(&exhausted_everywhere)
        } else {
            Vec::new()
        };
        // Pass 2, the forge half, `gather_concurrency` repos at once
        // (#12256). Each worker carries the tick's read deadline, its trace
        // parent and the runtime context; a repo past the deadline is
        // skipped as before. Results come back in walk order.
        let listing_started = Instant::now();
        // One snapshot per tick (#12306): the Mirror backend makes its one
        // worklist request here; Direct lists each repo as the gather asks.
        let snapshot = self.discovery.begin_tick(input.discovery, now);
        let read_scope = crate::gh_invocation::read_deadline::snapshot();
        let parent = crate::gh_invocation::telemetry::thread_parent();
        let runtime = tokio::runtime::Handle::try_current().ok();
        let concurrency = input.gather_concurrency.max(1);
        let job_meta: Vec<usize> = jobs.iter().map(|j| j.idx).collect();
        let listed = super::gather_budget::run_ordered(
            job_meta,
            concurrency,
            || {
                (
                    crate::gh_invocation::read_deadline::install(read_scope),
                    crate::gh_invocation::telemetry::enter_parent(parent.clone()),
                    runtime.as_ref().map(tokio::runtime::Handle::enter),
                )
            },
            |_, idx| {
                let guaranteed = {
                    let mut walk = lock(&walk);
                    if !walk.admit(idx, deadline_passed(input.deadline, Instant::now())) {
                        return None;
                    }
                    walk.is_guaranteed()
                };
                Some(list_one(
                    input,
                    &registries[idx],
                    idx,
                    guaranteed,
                    &snapshot,
                    &held_capabilities,
                ))
            },
        );
        let listing_ms = millis(listing_started.elapsed());
        // The other listing readers (blocked queue, quarantine and claim
        // reconciliation) read this tick's repos instead of listing (#12307).
        crate::discovery::published::publish(&snapshot);
        // Stage arrivals diffed from the same snapshot (#12869); no forge call.
        crate::observability::stage_entry_fact::observe(&snapshot);
        // Hold-age gauges from the same snapshot (#12369); no forge call.
        crate::observability::ops::hold_age::observe(&snapshot);
        // Pass 3, serial and in walk order: stage entry, weighing, shaping.
        let filter_started = Instant::now();
        // Resolved once per tick: the weighing's host (#7456) and the draw's
        // seed name the same host.
        let host_id = crate::sweep_registry::host_identity();
        let now_ts = now.timestamp();
        let writer_holds_before_draw: HashMap<_, _> =
            forge_bucket_book::writer_holds_snapshot(now_ts)
                .into_iter()
                .collect();
        let mut jobs: Vec<Option<GatherJob>> = jobs.into_iter().map(Some).collect();
        for (pos, result) in listed {
            let Some(job) = jobs.get_mut(pos).and_then(Option::take) else {
                continue;
            };
            let GatherJob {
                idx,
                fixes_only,
                repo,
                weight,
                pool_exhausted_roles,
                escalated,
            } = job;
            let root = &input.roots[idx];
            let registry = &registries[idx];
            let listed = match result {
                Ok(Some(l)) => l,
                Ok(None) => continue,
                Err(e) => {
                    self.starvation.record(root, true, escalated);
                    log::warn!("work_finder: {}: step listing failed: {e:#}", root.display());
                    notes.push((idx, Some(e), None, 0));
                    continue;
                }
            };
            let gathered = super::gather::finish(listed, root, &mut self.provider, now);
            self.starvation.record(
                root,
                gathered.stale_listing || !gathered.pulls_complete,
                escalated,
            );
            if journal_state {
                reevals.insert(idx, gathered.reevals.clone());
            }
            let (cooldowns, mut claims) = {
                let reg = registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (reg.draw_cooldowns(now, &gathered), reg.draw_claims())
            };
            // #13026: read each tick, so a change needs no roll.
            claims.merge_concurrency = crate::config_resolver::champion_merge_concurrency(root);
            let ctx = WeighContext {
                now,
                build_backoff_engaged: input.build_backoff.get(idx).copied().unwrap_or(false),
                pool_exhausted_roles,
                // #15971: a parked review lane keeps the repo's Judge and
                // Doctor steps out of the pool.
                parked_roles: super::review_lane_park::parked_roles(gathered.parked.is_some()),
                host_id: host_id.clone(),
                workspace_idx: idx,
                cooldowns,
            };
            let mut weighing = weigh(&gathered.inputs, &ctx, &ItemWeights::for_root(root));
            // #7456: an item pinned to other hosts never entered the pool;
            // name each, as the retired finder's step 0b did (#16248).
            for e in weighing
                .excluded_items
                .iter()
                .filter(|e| e.exclusion == Exclusion::HostConstraint)
            {
                if let Some(input) = gathered.inputs.iter().find(|i| i.item == e.item) {
                    log::info!(
                        "work_finder: {repo}: {}",
                        input
                            .host_constraint
                            .skip_line(input.item.target().unwrap_or_default(), &host_id)
                    );
                }
            }
            // #13367: a queue-mode repo's merge limit follows its eligible debt.
            let eligible = weighing
                .pool
                .iter()
                .filter(|c| c.step == Step::ChampionMerge)
                .count();
            claims.merge_concurrency = effective_merge_limit(
                gathered.queue_mode,
                claims.merge_concurrency,
                eligible,
                crate::role_runner::demand::read_demand_config(root).lane_k,
            );
            let listing = ListingState {
                pulls_complete: gathered.pulls_complete,
                stale_listing: gathered.stale_listing,
                fixes_only,
            };
            // `in_flight_repo` (#12185): the repo's items this host runs plus
            // the live claims peers advertise, counted before the claimed
            // items leave the pool.
            let in_flight = claims.items.len();
            let held = shape_pool(&mut weighing, &claims, listing);
            exclude_incompatible_builders(&mut weighing, registry);
            champion_gates.insert(
                idx,
                (
                    repo.clone(),
                    ChampionGates::from_weighing(now, &gathered, &ctx.cooldowns, &weighing),
                ),
            );
            // #13029: the merge lane's per-PR waits, from what the shape just did.
            crate::observability::lane_wait::observe(&repo, &weighing, &claims);
            if held > 0 {
                log::warn!(
                    "work_finder: {repo}: {held} Builder step(s) held this tick: the {} cannot \
                     vouch for them (fail closed, #12025)",
                    if gathered.stale_listing {
                        "item listing is the last good one"
                    } else {
                        "open-PR listing could not be read"
                    }
                );
            }
            notes.push((idx, None, Some(listing), held));
            actionable.extend(actionable_point(&repo, Some(&weighing)));
            workspaces.push(StepWorkspace {
                idx,
                repo: repo.clone(),
                weight,
                in_flight,
                weighing,
                halted: false,
                created_at: gathered.created_at,
                merge_slots: claims.merge_slots_free(),
                merge_concurrency: claims.merge_limit(),
                merge_eligible: eligible,
                merges_in_flight: claims.merges_in_flight.len(),
                // #13746: the workspace's writer route, when a confirmed
                // exhaustion hold stands for it — its candidates wait before
                // the draw until the reset.
                writer_hold: crate::writer_limit::WriterLimited::claim_route_key(root, &repo)
                    .and_then(|key| writer_holds_before_draw.get(&key).copied())
                    .and_then(|until| tick::WriterHold::from_reset(until, now_ts)),
            });
        }
        let filter_ms = millis(filter_started.elapsed());
        let walk = walk
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let gather = walk.stats(Instant::now());
        self.next_start = walk.next_start();
        let deadline_skipped: Vec<usize> = walk.skipped_indices().to_vec();
        if gather.truncated {
            log::warn!(
                "work_finder: step gather truncated by the tick deadline after {}ms: {} repo(s) \
                 gathered, {} skipped; the next tick starts at the first skipped (#12074)",
                gather.gather_ms,
                gather.repos_gathered,
                gather.repos_skipped
            );
        }
        // The draw keeps its workspace order whatever the walk's rotation.
        workspaces.sort_by_key(|w| w.idx);
        // Pool-wide, so read once, from the primary workspace like the
        // work-finder's own hot-applied config.
        let knobs = input
            .roots
            .first()
            .map_or_else(PoolKnobs::default, |root| PoolKnobs::for_root(root));
        if journal_state {
            let observed = workspaces
                .iter()
                .filter(|w| !w.halted)
                .map(|w| w.idx)
                .collect();
            crate::observability::dispatch_state::observe(
                super::state_rows::state_rows(&workspaces, &reevals, &knobs),
                &observed,
                input.roots,
            );
        }
        crate::observability::ops::emit_metrics(actionable);
        if let Err(e) = self.provider.flush() {
            log::debug!("work_finder: stage-entry cache not written: {e}");
        }
        let total: usize = occupied.iter().sum();
        let mut spawner = RegistrySpawner {
            registries,
            roots: input.roots.to_vec(),
            spent: Duration::ZERO,
            attempts: 0,
            concurrency: input.spawn_concurrency.max(1),
            parts: StepSpawnTimings::default(),
            recheck: input.discovery.is_worklist().then(|| self.recheck.clone()),
            writer_holds_before_draw,
            retried_roles,
        };
        self.recheck.begin_tick();
        let minute = u64::try_from(now.timestamp() / 60).unwrap_or(0);
        let seed = SeedBase {
            minute,
            host: host_id,
            tick_counter: tick::next_tick_counter(),
        };
        // The draw spawns from what was gathered: its pre-claim reads run
        // normally, outside the gather's read deadline (#12074).
        let _spawning = crate::gh_invocation::read_deadline::suspend();
        let draw_started = Instant::now();
        let free_slots = input.max_concurrent.saturating_sub(total);
        crate::fleet_dispatch::worker::note_capacity(free_slots, &host_roles);
        let offers = self.request_work(input.roots.first(), free_slots, &host_roles);
        // #12450: a host in fleet-dispatch fallback draws one round, with no
        // free `claim_lost`; unchanged with the flag off.
        let (free_slots, fallback) = input.roots.first().map_or((free_slots, false), |root| {
            crate::fleet_dispatch::worker::tick_budget(
                root,
                free_slots,
                input.spawn_concurrency.max(1),
            )
        });
        let local_role_holds = input.roots.first().map_or_else(BTreeSet::new, |root| {
            crate::fleet_dispatch::worker::local_role_holds(root, Instant::now())
        });
        let result = tick::run_with_role_holds(
            workspaces,
            StepTickLimits {
                free_slots,
                spawn_concurrency: input.spawn_concurrency.max(1),
                fallback,
            },
            &seed,
            &knobs,
            &mut spawner,
            &offers,
            &local_role_holds,
            &mut |listed| {
                let Some(publish) = input.on_listed else {
                    return;
                };
                publish(listed_report(listed, &notes, &deadline_skipped, input));
            },
        );
        // An offer the tick did not claim failed a gate or found no slot:
        // give it back so its row does not sit out the captain's TTL.
        let declined = crate::fleet_dispatch::worker::decline_offered("not_eligible");
        if declined > 0 {
            log::info!("fleet_dispatch: gave back {declined} offered item(s) the gates refused");
        }
        let draw_total = draw_started.elapsed();
        let mut report = result.report;
        for row in &report.queue {
            if row.step.map(StepRole::from) != Some(StepRole::ChampionMerge) {
                continue;
            }
            if let (Some((_, gates)), Some(disposition)) =
                (champion_gates.get_mut(&row.key.workspace_idx), row.disposition)
            {
                gates.finish_draw(row.key.number, disposition, row.detail.as_deref());
            }
        }
        for (_, (repo, gates)) in champion_gates {
            self.note_champion_gate(&repo, gates, |pr, gate| {
                log::info!("work_finder: {repo}: #{pr} {gate}");
            });
        }
        report.gather = Some(gather);
        report.discovery = Some(snapshot.stats());
        report.phases = Some(TickPhases {
            listing_ms,
            filter_ms,
            draw_ms: millis(draw_total.saturating_sub(spawner.spent)),
            spawn_ms: millis(spawner.spent),
            spawn_attempts: spawner.attempts,
            gather_concurrency: concurrency,
            spawn_concurrency: spawner.concurrency,
            spawn_parts: SpawnParts {
                resolve_ms: millis(spawner.parts.resolve),
                claim_ms: millis(spawner.parts.claim),
                launch_ms: millis(spawner.parts.launch),
                account_ms: millis(spawner.parts.account),
            },
        });
        report.passes = Some(TickPasses {
            draws: result.draws,
            draws_unspawned: result.draws_unspawned,
            merge_deferred: result.merge_deferred,
            merge_concurrency: result.merge_concurrency,
            merge_eligible: result.merge_eligible,
            merges_in_flight: result.merges_in_flight,
            by_reason: result.passes.clone(),
            budget: result.budget,
            stop: Some(result.stop.as_str()),
        });
        for (idx, failed, listing, held) in &notes {
            note_listing(&mut report, *idx, failed.as_ref(), *listing, *held);
        }
        // #15182: a repo the gather deadline skipped was never listed this
        // tick — its ready queue is unread, not empty. Recording the listing
        // incomplete gives it the same #11139 treatment a partial listing
        // already gets, so consumers that read a missing row as a departure
        // (the disposition tracker, dwell, dispatch eligibility) preserve its
        // rows instead of emitting false `left_queue` observations.
        for idx in &deadline_skipped {
            report.note_listing(*idx, false);
        }
        report.occupancy = Some(total + report.dispatched);
        report.note_halts(input.halted, Some(input.halt_causes), input.roots.len());
        if !result.passes.is_empty() {
            log::info!(
                "work_finder: step tick: {} draw(s), {} spawned of {} slot(s), stopped {}, \
                 passes {:?}",
                result.draws,
                report.dispatched,
                result.budget,
                result.stop.as_str(),
                result.passes
            );
        }
        report
    }
}

/// The merge queue's `max_entries_to_build` when the ruleset is not read:
/// GitHub's own default, so the demand rule never asks for more concurrent
/// hand-offs than a default queue builds at once (#13367).
pub const DEFAULT_QUEUE_BUILD_CAP: usize = 5;

/// The effective Champion merge limit of a queue-mode repo (#13367):
/// `clamp(ceil(eligible / laneK), floor, DEFAULT_QUEUE_BUILD_CAP)`, with the
/// configured `champion.mergeConcurrencyPerRepo` as the floor (an operator who
/// sets it higher than the cap keeps it). `eligible` is the repo's
/// `champion_merge` pool, so a drained debt falls back to the floor. Pure.
#[must_use]
pub fn demand_merge_limit(floor: usize, eligible: usize, lane_k: usize) -> usize {
    let floor = floor.max(1);
    eligible
        .div_ceil(lane_k.max(1))
        .min(DEFAULT_QUEUE_BUILD_CAP)
        .max(floor)
}

/// The Champion merge limit a repo runs the tick with (#13367): the demand
/// rule on a queue-mode repo, the configured `champion.mergeConcurrencyPerRepo`
/// untouched on a direct-mode one, whatever its eligible debt. Pure.
#[must_use]
pub fn effective_merge_limit(
    queue_mode: bool,
    configured: usize,
    eligible: usize,
    lane_k: usize,
) -> usize {
    if queue_mode {
        demand_merge_limit(configured, eligible, lane_k)
    } else {
        configured
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "driver_tests.rs"]
mod tests;
