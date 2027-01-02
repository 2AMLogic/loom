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
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::discovery::BackendKind;

use super::gather_budget::{
    deadline_passed, millis, GatherWalk, SpawnParts, Starvation, TickPasses, TickPhases,
    GUARANTEED_FLOOR,
};
use super::item_draw::{weigh, DrawInput, Exclusion, ItemWeights, PoolKnobs, WeighContext};
use super::spawn_wait::{SpawnWait, SpawnsInFlight, HOLD_SPAWN_WAIT};
use super::stage_entry::{default_cache_path, StageEntryProvider, DEFAULT_EVENTS_BUDGET};
use super::tick::{self, SeedBase, SpawnResult, StepSpawner, StepTickLimits, StepWorkspace};
use crate::forge_bucket_book::{self, BucketKey};
use crate::step_role::StepRole;
use crate::sweep_registry::step_spawn::draw_claims::DrawClaims;
use crate::sweep_registry::step_spawn::{
    ListedRepo, StepRefusal, StepSpawnRequest, StepSpawnTimings,
};
use crate::sweep_registry::SweepRegistry;
use crate::telemetry::ops::{MetricName, MetricPoint};
use crate::work_finder::affected_files::Surfaces;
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
    /// captures the queue count from it for publication during a slow draw.
    pub on_listed: Option<&'a (dyn Fn(&TickReport) + Sync)>,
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

/// The same-tick file-overlap gate's view of a listed workspace (#9781,
/// #17750): every item's `## Affected Files` paths, and the surface this
/// host's live claims in the repo occupy. The `loom:building` label alone
/// does not occupy: an issue keeps it while its PR is open (#17938). Pure.
pub fn surfaces_of(inputs: &[DrawInput], claims: &DrawClaims) -> Surfaces {
    let mut surfaces = Surfaces::default();
    for input in inputs {
        let Some(surface) = &input.surface else {
            continue;
        };
        let Some(number) = input.item.issue.or(input.item.pr) else {
            continue;
        };
        surfaces.surfaces.insert(number, surface.clone());
        if claims.items.contains(&number) {
            surfaces.occupied.extend(surface.iter().cloned());
        }
    }
    surfaces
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
/// where the next gather starts (#12074), and the host's one budget the
/// tick shares with the role runner (#17548).
pub struct StepDriver {
    /// The host's one concurrency budget, shared with the role runner: the
    /// tick counts the role runs against it and reserves each spawn's slot
    /// on it.
    budget: Arc<crate::host_budget::HostBudget>,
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
    /// How long a tick waits on its spawns, and the attempts that outlasted
    /// the tick that started them (#14560).
    spawn_wait: SpawnWait,
    spawns: SpawnsInFlight,
    /// The Curator intake reconcile pass (#10041), run once per root before
    /// the tick's gather (#17750): `intake_reconcile::maybe_run`.
    intake: fn(&Path, &Path) -> usize,
}

impl StepDriver {
    /// A driver drawing its slots from `budget`, the daemon's shared host
    /// budget (#17548).
    #[must_use]
    pub fn new(budget: Arc<crate::host_budget::HostBudget>) -> Self {
        Self::with_budget(budget)
    }

    /// A driver on its own unbounded budget: the tick's `maxConcurrent` and
    /// the registries' occupancy alone bound it, as before #17548.
    #[cfg(test)]
    #[must_use]
    pub fn unbounded() -> (Self, Arc<crate::host_budget::HostBudget>) {
        let budget = Arc::new(crate::host_budget::HostBudget::new(usize::MAX));
        (Self::with_budget(Arc::clone(&budget)), budget)
    }

    fn with_budget(budget: Arc<crate::host_budget::HostBudget>) -> Self {
        Self {
            budget,
            discovery: crate::discovery::Discovery::default(),
            provider: StageEntryProvider::load(default_cache_path(), DEFAULT_EVENTS_BUDGET),
            next_start: 0,
            starvation: Starvation::default(),
            requests: None,
            recheck: crate::discovery::recheck::Shared::default(),
            champion_gates: HashMap::new(),
            spawn_wait: SpawnWait::default(),
            spawns: SpawnsInFlight::default(),
            intake: crate::intake_reconcile::maybe_run,
        }
    }
}

#[cfg(test)]
impl Default for StepDriver {
    /// [`StepDriver::unbounded`]. Tests of the shared budget build with
    /// [`StepDriver::new`] instead.
    fn default() -> Self {
        Self::unbounded().0
    }
}

/// The registries' step spawn, with the lock released around containment,
/// the pre-claim and the account-selection poll
/// ([`SweepRegistry::spawn_step_unlocked`]). A round's spawns, one per repo,
/// each run on their own thread, `concurrency` at once (#12298), and the tick
/// waits on them no longer than `wait` allows (#14560). With a `concurrency`
/// of 1 they run inline, one at a time, and the tick waits for each.
struct RegistrySpawner {
    ctx: Arc<SpawnContext>,
    /// Wall time spent inside spawns this tick (#12256).
    spent: Duration,
    attempts: usize,
    /// How many of a round's spawns run at once (#12298).
    concurrency: usize,
    /// Where the spawns' time went, summed over attempts (#12298).
    parts: StepSpawnTimings,
    wait: SpawnWait,
    began: Instant,
    spawns: SpawnsInFlight,
    /// Attempts this tick stopped waiting for: each still has its slot.
    left: usize,
}

/// What one attempt reads, shared with the attempts that outlast their tick.
struct SpawnContext {
    /// The live addresses resolved for this worklist draw, by workspace.
    listed: HashMap<usize, ListedRepo>,
    registries: Vec<Arc<Mutex<SweepRegistry>>>,
    roots: Vec<PathBuf>,
    /// The host's one budget (#17548): each attempt reserves its slot on it
    /// before the claim and releases it once the claim landed or failed.
    budget: Arc<crate::host_budget::HostBudget>,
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
        if crate::rate_limit_breaker::global()
            .is_some_and(|rl| rl.skip_if_suppressed("work_finder", now))
        {
            return Some(tick::HOLD_RATE_LIMIT_BREAKER);
        }
        if self.concurrency > 1 && self.began.elapsed() >= self.wait.phase {
            return Some(HOLD_SPAWN_WAIT);
        }
        // #17548: a role run (or a step this tick has not seen) filled the
        // shared budget since the tick counted its slots. Every later spawn
        // would be refused the same way, so the draws stop here.
        self.ctx.budget.is_full().then_some(tick::HOLD_HOST_BUDGET)
    }

    fn spawn(&mut self, idx: usize, request: &StepSpawnRequest) -> SpawnResult {
        if self.concurrency > 1 {
            return self
                .spawn_batch(&[(idx, request.clone())])
                .pop()
                .unwrap_or_else(|| SpawnResult::Refused("spawn_failed".to_string()));
        }
        let started = Instant::now();
        let (result, parts) = self.ctx.spawn_one(idx, request, false);
        self.spent += started.elapsed();
        self.attempts += 1;
        self.parts.add(&parts);
        result
    }

    fn spawn_batch(&mut self, batch: &[(usize, StepSpawnRequest)]) -> Vec<SpawnResult> {
        if self.concurrency <= 1 {
            return batch
                .iter()
                .map(|(idx, request)| self.spawn(*idx, request))
                .collect();
        }
        // Each thread carries the trace parent and the runtime context, as
        // the gather's do; the draw's reads run outside the tick deadline,
        // so the (suspended) read scope goes along as it is.
        let started = Instant::now();
        let read_scope = crate::gh_invocation::read_deadline::snapshot();
        let parent = crate::gh_invocation::telemetry::thread_parent();
        let runtime = tokio::runtime::Handle::try_current().ok();
        let (answer, answers) = std::sync::mpsc::channel();
        let mut ids = Vec::with_capacity(batch.len());
        for (pos, (idx, request)) in batch.iter().enumerate() {
            let root = self.ctx.roots.get(*idx).cloned().unwrap_or_default();
            let attempt = self.spawns.begin(&root, request);
            ids.push(attempt.id);
            let (ctx, idx, request) = (Arc::clone(&self.ctx), *idx, request.clone());
            let (parent, runtime, answer) = (parent.clone(), runtime.clone(), answer.clone());
            let thread = std::thread::Builder::new()
                .name("loom-step-spawn".into())
                .spawn(move || {
                    let _scopes = (
                        crate::gh_invocation::read_deadline::install(read_scope),
                        crate::gh_invocation::telemetry::enter_parent(parent),
                        runtime.as_ref().map(tokio::runtime::Handle::enter),
                    );
                    let (result, parts) = ctx.spawn_one(idx, &request, true);
                    // Settled before it answers, so a tick that has the
                    // answer never also counts the attempt as in flight.
                    attempt.settle(&result);
                    let _ = answer.send((pos, result, parts));
                });
            if let Err(e) = thread {
                log::warn!("work_finder: could not start a step spawn thread: {e}");
            }
        }
        drop(answer);
        let until = (self.began + self.wait.phase).max(started + self.wait.round);
        let mut results = vec![None; batch.len()];
        let unanswered = loop {
            match answers.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok((pos, result, parts)) => {
                    self.parts.add(&parts);
                    results[pos] = Some(result);
                }
                // Every thread is done: one that did not answer panicked, or
                // never started, and is a failed spawn.
                Err(RecvTimeoutError::Disconnected) => {
                    break SpawnResult::Refused("spawn_failed".to_string());
                }
                Err(RecvTimeoutError::Timeout) => break SpawnResult::Pending,
            }
        };
        self.spent += started.elapsed();
        self.attempts += batch.len();
        // In batch order, whatever order they finished in.
        results
            .into_iter()
            .zip(ids)
            .map(|(result, id)| {
                result.unwrap_or_else(|| {
                    if unanswered == SpawnResult::Pending {
                        self.spawns.leave(id);
                        self.left += 1;
                    }
                    unanswered.clone()
                })
            })
            .collect()
    }
}

impl SpawnContext {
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
            .and_then(|root| crate::forge_mirror::resolve_repo(root))
        else {
            return;
        };
        recheck.report(&repo, item, refusal.reason, &refusal.detail);
    }

    /// One spawn. `host_gate`: the tick runs spawns concurrently, so the
    /// launch keeps the host-wide stagger gap (#3887, #12298), against an
    /// earlier tick's attempts too; a serial tick (`spawnConcurrency` 1)
    /// launches exactly as before.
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
        // #17548: the spawn's final admission, under the shared budget's one
        // lock, against the steps the registries run now, the spawns still
        // pending and the role runs — never the tick's earlier count. The
        // reservation covers this attempt until its claim lands in the
        // registry or fails, so no role takes the slot meanwhile; a refusal
        // or a failed pre-claim releases it.
        let Some(_slot) = self.budget.reserve_step() else {
            return (SpawnResult::Refused(tick::HOLD_HOST_BUDGET.to_string()), parts);
        };
        let on_refusal = |refusal: Option<&StepRefusal>| {
            let root = self.roots.get(idx)?;
            let retried_pool = self
                .retried_roles
                .get(&idx)
                .is_some_and(|roles| roles.contains(request.role.role_name()));
            super::step_end::record_refusal(root, registry, request, refusal, retried_pool)
        };
        let result = match SweepRegistry::spawn_step_with_refusal(
            registry,
            request,
            &mut parts,
            host_gate,
            self.listed.get(&idx),
            on_refusal,
        ) {
            Ok(_) => SpawnResult::Spawned,
            Err(e) => {
                let reason = refusal_reason(&e);
                if let Some((refusal, secs)) = e
                    .downcast_ref::<StepRefusal>()
                    .filter(|r| {
                        r.reason == super::tick::REFUSAL_CAPTAIN_COOLDOWN
                            || r.reason == super::tick::REFUSAL_SKIPPED_UNCHANGED
                    })
                    .and_then(|r| r.hold_secs.map(|secs| (r, secs)))
                {
                    lock(registry).arm_captain_hold(
                        request.item,
                        request.role,
                        secs,
                        request.inputs.as_ref(),
                        refusal.captain.as_deref(),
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

/// A gather job's repo, and when it is resolved (#18139).
enum JobTarget {
    /// By the gather, under its own deadline and concurrency (Direct).
    InGather,
    /// Before the gather, because the worklist request names it (Mirror).
    /// The gather lists this answer, even when it is `None`, so what the tick
    /// asked for and what it lists cannot differ.
    Resolved(Option<crate::discovery::Target>),
    /// The deadline passed before the worklist request: neither named nor
    /// gathered (Mirror).
    PastDeadline,
}

impl JobTarget {
    /// The slug the tick's worklist request names for this job.
    fn mirror_slug(&self) -> Option<&str> {
        match self {
            Self::Resolved(Some(target)) => target.mirror_slug(),
            _ => None,
        }
    }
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
    (idx, target): (usize, JobTarget),
    guaranteed: bool,
    snapshot: &crate::discovery::TickSnapshot,
    capabilities: &crate::capability::HostCapabilities,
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
    let target = match target {
        JobTarget::InGather => super::gather::listing_target(registry, snapshot.kind()),
        JobTarget::Resolved(target) => target,
        JobTarget::PastDeadline => None,
    };
    super::gather::list(root, registry, target, snapshot, red, capabilities)
}

pub(crate) fn occupancy(registry: &Arc<Mutex<SweepRegistry>>) -> usize {
    // A poisoned lock still holds the real claims; recover rather than report 0.
    let mut reg = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reg.reap_liveness();
    reg.occupied_issues().len()
}

/// The host budget's reading of the steps every provisioned registry runs
/// now (#17548): the same [`occupancy`] the tick takes, summed across the
/// pool. The daemon registers it on the role runner's guard
/// ([`crate::host_budget::HostBudget::register_steps`]) so every role
/// admission counts the live steps, an adopted run included, before any
/// step tick has read them.
pub fn step_sampler(pool: Arc<WorkspacePool>) -> crate::host_budget::StepSampler {
    Arc::new(move || pool.provisioned_registries().iter().map(occupancy).sum())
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
        weighing: &super::item_draw::Weighing,
    ) -> Self {
        use super::outcome_ledger::CooldownCause;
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
            // The gate the item's `eta.dispatch_state` row names (#17408).
            let reason = match e.gate {
                Some(gate) => {
                    let name = gathered
                        .reevals
                        .get(&pr)
                        .filter(|r| {
                            gate.source == CooldownCause::ForgeLadder
                                && r.binds_at(gathered.heads.get(&pr).map(String::as_str))
                                && r.due_at(now) == gate.until
                        })
                        .map_or_else(
                            || format!("{} cooldown", gate.source.as_str()),
                            |r| format!("re-evaluation ladder rung {}", r.rung),
                        );
                    format!(
                        "{name} holds until {}",
                        gate.until
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    )
                }
                None => e.exclusion.as_str().to_owned(),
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
        // #14560: read before the registries, so an attempt that lands between
        // the two reads is counted twice for this tick, never missed.
        let spawning = self.spawns.running();
        for run in &spawning {
            log::warn!(
                "work_finder: {} waits this tick: a {} step on #{} has been spawning for {}s \
                 (#14560)",
                run.root.display(),
                run.role,
                run.item,
                run.started.elapsed().as_secs()
            );
        }
        let occupied: Vec<usize> = registries.iter().map(occupancy).collect();
        // #17963: the host's and its seats' declarations, read once per tick.
        let capabilities = crate::capability::HostCapabilities::read();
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
                    spawn_pending: false,
                    halt_cause: input.halt_causes.get(idx).copied().flatten(),
                    surfaces: Surfaces::default(),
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
        // Curator intake reconcile (#10041): gives every unlabeled issue
        // `loom:triage` so Curator has one queue. The retired `loom:issue`
        // tick ran it from its per-root listing (#17747); the step tick is
        // that listing now (#17750). Cadence-gated, fail-soft, and gated by
        // the write scope and the W7 singleton inside `maybe_run`. A label
        // write, so it runs here — before the gather installs its read
        // deadline — and the same tick's listing sees the labels it applied.
        let gh_bin = crate::gh_invocation::gh_bin();
        for root in input.roots {
            (self.intake)(Path::new(&gh_bin), root);
        }
        let read_scope = crate::gh_invocation::read_deadline::snapshot();
        let parent = crate::gh_invocation::telemetry::thread_parent();
        let runtime = tokio::runtime::Handle::try_current().ok();
        let concurrency = input.gather_concurrency.max(1);
        let scope = || {
            (
                crate::gh_invocation::read_deadline::install(read_scope),
                crate::gh_invocation::telemetry::enter_parent(parent.clone()),
                runtime.as_ref().map(tokio::runtime::Handle::enter),
            )
        };
        let indices: Vec<usize> = jobs.iter().map(|j| j.idx).collect();
        let backend = input.discovery.backend();
        let mut job_targets: Vec<(usize, JobTarget)> = match backend {
            BackendKind::Direct => indices
                .into_iter()
                .map(|idx| (idx, JobTarget::InGather))
                .collect(),
            BackendKind::Mirror => {
                super::gather_budget::run_ordered(indices, concurrency, scope, |pos, idx| {
                    if pos > 0 && deadline_passed(input.deadline, Instant::now()) {
                        return Some((idx, JobTarget::PastDeadline));
                    }
                    // The first repo is the one the gather always admits, so
                    // its resolve gets the same floor (#12074).
                    let _floor = (pos == 0).then(|| {
                        crate::gh_invocation::read_deadline::at_least(
                            Instant::now() + GUARANTEED_FLOOR,
                        )
                    });
                    let target = super::gather::listing_target(&registries[idx], backend);
                    Some((idx, JobTarget::Resolved(target)))
                })
                .into_iter()
                .map(|(_, job)| job)
                .collect()
            }
        };
        // Resolving can use up the deadline too. The gather then takes only
        // its first repo, so the request names no other (#18139).
        if backend == BackendKind::Mirror && deadline_passed(input.deadline, Instant::now()) {
            for (_, target) in job_targets.iter_mut().skip(1) {
                *target = JobTarget::PastDeadline;
            }
        }
        // One snapshot per tick (#12306): the Mirror backend asks the
        // worklist for the repos the jobs will list, in batches (#18139);
        // Direct lists each repo as the gather asks.
        let snapshot = self.discovery.begin_tick(
            input.discovery,
            now,
            job_targets.iter().filter_map(|(_, t)| t.mirror_slug()),
        );
        let listed = super::gather_budget::run_ordered(
            job_targets,
            concurrency,
            scope,
            |_, (idx, target)| {
                let guaranteed = {
                    let mut walk = lock(&walk);
                    if matches!(target, JobTarget::PastDeadline) {
                        walk.skip(idx);
                        return None;
                    }
                    if !walk.admit(idx, deadline_passed(input.deadline, Instant::now())) {
                        return None;
                    }
                    walk.is_guaranteed()
                };
                Some(list_one(
                    input,
                    &registries[idx],
                    (idx, target),
                    guaranteed,
                    &snapshot,
                    &capabilities,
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
        let mut spawn_targets = HashMap::new();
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
            let mut listed = match result {
                Ok(Some(l)) => l,
                Ok(None) => continue,
                Err(e) => {
                    self.starvation.record(root, true, escalated);
                    log::warn!("work_finder: {}: step listing failed: {e:#}", root.display());
                    notes.push((idx, Some(e), None, 0));
                    continue;
                }
            };
            // A captain assignment names only owner/name, and the lease
            // writes use gh's default host. Never reserve that host's item
            // for a listing from a different forge (#18139).
            if let Some(host) = &listed.elsewhere {
                log::warn!("work_finder: skipping draw for {} on {host}: the claim would reach another host", listed.slug);
                continue;
            }
            let repo = if let Some(target) = listed.spawn.take() {
                spawn_targets.insert(idx, target);
                listed.slug.clone()
            } else {
                repo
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
            claims.merge_concurrency =
                effective_merge_limit(gathered.queue_mode, claims.merge_concurrency, eligible);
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
                (repo.clone(), ChampionGates::from_weighing(now, &gathered, &weighing)),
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
                spawn_pending: spawning.iter().any(|run| run.root == *root),
                halt_cause: None,
                surfaces: surfaces_of(&gathered.inputs, &claims),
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
        // The slots the tick may fill: the shared ceiling less every run on
        // the host, steps and roles together (#17548). The role count is a
        // snapshot for the fleet's capacity and the draw; each spawn's own
        // reservation is the final check against a live count.
        let step_total = occupied.iter().sum::<usize>() + spawning.len();
        let total = step_total + self.budget.role_count();
        self.budget.set_ceiling(input.max_concurrent);
        let mut spawner = RegistrySpawner {
            ctx: Arc::new(SpawnContext {
                listed: spawn_targets,
                registries,
                roots: input.roots.to_vec(),
                budget: Arc::clone(&self.budget),
                recheck: input.discovery.is_worklist().then(|| self.recheck.clone()),
                writer_holds_before_draw,
                retried_roles,
            }),
            spent: Duration::ZERO,
            attempts: 0,
            concurrency: input.spawn_concurrency.max(1),
            parts: StepSpawnTimings::default(),
            wait: self.spawn_wait,
            began: Instant::now(),
            spawns: self.spawns.clone(),
            left: 0,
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
            &mut |report| {
                for (idx, failed, listing, held) in &notes {
                    note_listing(report, *idx, failed.as_ref(), *listing, *held);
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
                report.note_halts(input.halted, Some(input.halt_causes), input.roots.len());
                if let Some(observe) = input.on_listed {
                    observe(report);
                }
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
        report.dirty_seats_skipped = crate::tokens_pool::private_workspace::take_dirty_seat_skips();
        if report.dirty_seats_skipped > 0 {
            log::info!(
                "work_finder: step tick: {} seat(s) skipped as remembered dirty since the last \
                 tick (#18060)",
                report.dirty_seats_skipped
            );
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
        // Every slot in use when the tick finished, steps and roles together
        // (#17548); the step-only count is the sweep pool's own reading.
        report.step_occupancy = Some(step_total + report.dispatched + spawner.left);
        report.occupancy =
            Some(step_total + report.dispatched + spawner.left + self.budget.role_count());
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

/// Eligible merges per step of a queue-mode repo's merge limit (#13367): the
/// default the retired role-runner lane rule (#10630) used, now a constant
/// (#17748).
pub const MERGE_LIMIT_K: usize = 10;

/// The effective Champion merge limit of a queue-mode repo (#13367):
/// `clamp(ceil(eligible / MERGE_LIMIT_K), floor, DEFAULT_QUEUE_BUILD_CAP)`, with
/// the configured `champion.mergeConcurrencyPerRepo` as the floor (an operator
/// who sets it higher than the cap keeps it). `eligible` is the repo's
/// `champion_merge` pool, so a drained debt falls back to the floor. Pure.
#[must_use]
pub fn demand_merge_limit(floor: usize, eligible: usize) -> usize {
    let floor = floor.max(1);
    eligible
        .div_ceil(MERGE_LIMIT_K)
        .min(DEFAULT_QUEUE_BUILD_CAP)
        .max(floor)
}

/// The Champion merge limit a repo runs the tick with (#13367): the demand
/// rule on a queue-mode repo, the configured `champion.mergeConcurrencyPerRepo`
/// untouched on a direct-mode one, whatever its eligible debt. Pure.
#[must_use]
pub fn effective_merge_limit(queue_mode: bool, configured: usize, eligible: usize) -> usize {
    if queue_mode {
        demand_merge_limit(configured, eligible)
    } else {
        configured
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "driver_tests.rs"]
mod tests;
