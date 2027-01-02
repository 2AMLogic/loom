//! A step spawn that releases the registry lock around its slow parts
//! (#11909, the #11961 review): the work finder's step tick calls this.
//!
//! Runtime admission can probe a container, and a non-Builder pre-claim
//! can read and write the forge. Neither may hold up the reaper, IPC or
//! status readers waiting for the registry.
//!
//! 1. **locked**: the roll gate and a copy of the configuration;
//! 2. **unlocked**: the Builder worktree compatibility check, then the captain's
//!    claim when fleet dispatch is on
//!    ([`captain_claim`], #12450: a refusal ends here, with no forge call),
//!    a Builder step's landed check ([`landed_at_spawn`],
//!    #12251), then the role's resolvers, containment included — pinned to the
//!    runtime it ran on, and never contained, when this launch is a
//!    rate-limited step's relaunch (#16601, [`SweepRegistry::step_relaunch`]) —
//!    then a Judge step's CI-pending check ([`ci_pending_at_spawn`], #15972);
//! 3. **locked**: the sweep id, the item's lock, and the pre-claim
//!    command;
//! 4. **unlocked**: the pre-claim (non-Builder roles), then a granted Doctor
//!    step's consumption of its cycle grant (#17447,
//!    `step_dispatch::doctor_grant::consume`): the one forge write that
//!    makes the grant single-use, made only once this step holds the lease;
//! 5. **locked**: the roll gate again (a roll may have paused spawns while the
//!    lock was released), a Builder's claim flip and lease comment (the same
//!    phase a sweep takes it in), the stagger and the spawn;
//! 6. **unlocked**: the account-selection poll;
//! 7. **locked**: [`SweepRegistry::finish_step_spawn`].
//!
//! A refusal after a captain's grant gives the grant back
//! ([`give_back`]), and the spawned step carries it to its release.
//!
//! A grant that **deferred its lease comment** (#17576) changes two points
//! of this order: the pre-claim in phase 4 runs with `--lease-deferred`
//! (every check, nothing written), and the record that tells the session its
//! comment is deferred is written just before the spawn in phase 5 — so the
//! session's own `lease pr claim` posts nothing either — and is removed if
//! the spawn fails. The daemon's writer starts in phase 7
//! ([`super::lease`]).
//!
//! The item's lock taken in phase 3 is what keeps another dispatcher off the
//! item while the lock is released.

use super::*;

fn locked(registry: &Arc<Mutex<SweepRegistry>>) -> std::sync::MutexGuard<'_, SweepRegistry> {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Run `f` off the async runtime's worker when called from a multi-thread
/// one; `block_in_place` panics on a current-thread runtime, where `f` just
/// runs inline (B8).
pub(crate) fn blocking<T>(f: impl FnOnce() -> T) -> T {
    let multi = tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// Where one step spawn's time went (#12298), for the tick span's
/// `loom.dispatch.phase.spawn_*_ms`. A refused spawn stops adding at the
/// phase that refused it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepSpawnTimings {
    /// Phase 2: a Builder step's landed check, then the role's resolvers,
    /// containment included.
    pub resolve: Duration,
    /// Phases 3 and 4, and a Builder's claim flip and lease comment.
    pub claim: Duration,
    /// Phase 5 but the Builder's claim: the roll gate, the stagger, the
    /// spawn.
    pub launch: Duration,
    /// Phases 6 and 7: the preflight poll, grant settlement and the record.
    pub account: Duration,
}

impl StepSpawnTimings {
    /// Add `other` to `self`.
    pub fn add(&mut self, other: &Self) {
        self.resolve += other.resolve;
        self.claim += other.claim;
        self.launch += other.launch;
        self.account += other.account;
    }
}

impl SweepRegistry {
    /// Spawn one step with the lock released around containment and the
    /// pre-claim (module docs).
    ///
    /// # Errors
    /// A [`StepRefusal`] (downcastable) naming why nothing ran; every side
    /// effect taken so far is undone.
    pub fn spawn_step_unlocked(
        registry: &Arc<Mutex<Self>>,
        request: &StepSpawnRequest,
    ) -> Result<DispatchOutcome> {
        Self::spawn_step_unlocked_timed(registry, request, &mut StepSpawnTimings::default(), false)
    }

    /// [`Self::spawn_step_unlocked`], adding where its time went to
    /// `timings` (#12298). `host_gate`: this spawn may run beside spawns in
    /// other repos (a concurrent tick), so its launch also keeps the
    /// host-wide stagger gap ([`super::launch_gate`]).
    ///
    /// # Errors
    /// As [`Self::spawn_step_unlocked`].
    pub fn spawn_step_unlocked_timed(
        registry: &Arc<Mutex<Self>>,
        request: &StepSpawnRequest,
        timings: &mut StepSpawnTimings,
        host_gate: bool,
    ) -> Result<DispatchOutcome> {
        Self::spawn_step_with_refusal(registry, request, timings, host_gate, |_| {
            locked(registry).relaunch_wait_secs(request.item, request.role)
        })
    }

    /// Account for a refusal before giving its grant back so the reservation
    /// can cover the cooldown the ledger actually armed.
    pub(crate) fn spawn_step_with_refusal(
        registry: &Arc<Mutex<Self>>,
        request: &StepSpawnRequest,
        timings: &mut StepSpawnTimings,
        host_gate: bool,
        on_refusal: impl FnOnce(Option<&StepRefusal>) -> Option<u64>,
    ) -> Result<DispatchOutcome> {
        let grant = std::cell::OnceCell::new();
        let result = Self::try_spawn_step(registry, request, timings, host_gate, &grant);
        if let Err(error) = &result {
            let refusal = error.downcast_ref::<StepRefusal>();
            let relaunch_in_s = on_refusal(refusal);
            if let (Some(grant), Some(refusal)) = (grant.get(), refusal) {
                give_back(grant, refusal, relaunch_in_s);
            }
        }
        result
    }

    #[allow(clippy::too_many_lines)] // the seven phases, kept in order.
    fn try_spawn_step(
        registry: &Arc<Mutex<Self>>,
        request: &StepSpawnRequest,
        timings: &mut StepSpawnTimings,
        host_gate: bool,
        grant: &std::cell::OnceCell<crate::fleet_dispatch::worker::Grant>,
    ) -> Result<DispatchOutcome> {
        let mut mark = Instant::now();
        let mut lap = |slot: &mut Duration| {
            let now = Instant::now();
            *slot += now.saturating_duration_since(mark);
            mark = now;
        };
        let (item, role, kind) = (request.item, request.role, request.kind());
        let (config, relaunch, roll) = {
            let reg = locked(registry);
            let roll = reg
                .roll_gate
                .admit(&kind)
                .map_err(|e| StepRefusal::new("roll_paused", e));
            // #16601: a rate-limited end may have left this pair a relaunch,
            // which this launch then is: on the runtime it ran on, in the
            // worktree it left. Read under the lock, before any phase can
            // refuse.
            (reg.config.clone(), reg.step_relaunch(item, role), roll)
        };
        let refuse = |mut refusal: StepRefusal| -> anyhow::Error {
            refusal.assignment_id = grant.get().map(|g| g.assignment_id.as_str().into());
            let mut reg = locked(registry);
            // #16601: the relaunch's own refusal says no runtime that can see
            // the refused launch's worktree could take it (the walk barred
            // containment and nothing else served): the retry is abandoned,
            // and the refusal takes the ordinary unavailable-runtime handling.
            if relaunch.is_some() && refusal.detail.contains(rate_limit_retry::CONTAINMENT_NOTE) {
                reg.abandon_rate_limit_retry(item, role);
            }
            reg.record_step_dispatch(
                request,
                dispatch_step::RESULT_REFUSED,
                refusal.reason,
                None,
                refusal.claim.as_deref(),
                refusal.assignment_id.as_deref(),
                refusal.captain.as_deref(),
                refusal.ci_gate.as_deref(),
                refusal.escalation.as_deref(),
            );
            log::info!(
                "sweep_registry: {} step on #{} not spawned — {refusal}",
                request.role,
                request.item
            );
            anyhow::Error::new(refusal)
        };
        if let Err(refusal) = roll {
            return Err(refuse(refusal));
        }
        if role == StepRole::Builder {
            if let Err(e) = blocking(|| config.check_builder_worktree()) {
                return Err(refuse(StepRefusal::new(
                    crate::step_dispatch::tick::REFUSAL_INSTALL_INCOMPATIBLE,
                    e.to_string(),
                )));
            }
        }
        let inputs = request.inputs.clone();
        // #17576: a merge, a review or a fix asks to start without its lease
        // comment when the captain's write gate stands. A Doctor drawn under
        // a cycle grant does not: the grant is consumed, in one forge write,
        // only once the step holds its lease, so it needs the comment first.
        let defer_lease = crate::fleet_dispatch::proto::defers_lease(role.as_str())
            && request.cycle_grant.is_none();
        match blocking(|| {
            captain_claim(&config.workspace_root, item, role, inputs.as_ref(), defer_lease)
        }) {
            Ok(Some(granted)) => {
                let _ = grant.set(granted);
            }
            Ok(None) => {}
            Err(refusal) => {
                lap(&mut timings.claim);
                return Err(refuse(refusal));
            }
        }
        // An offered grant may carry a deferral this step cannot honour.
        let lease_deferred = defer_lease && grant.get().is_some_and(|g| g.lease_deferred());
        lap(&mut timings.claim);
        // After the captain: resolving the listing target can ask the forge.
        let target = (role == StepRole::Builder)
            .then(|| locked(registry).open_pr_listing_target())
            .flatten();
        let landed = target
            .as_ref()
            .and_then(|t| blocking(|| landed_at_spawn(t, item)));
        if let Some(pr) = landed {
            lap(&mut timings.resolve);
            locked(registry).hold_landed_builder(item);
            return Err(refuse(landed_refusal(item, pr)));
        }
        // #16802: an issue whose streak of failed GLM-route Builder attempts
        // reached the threshold draws on Codex. The streak is read under the
        // lock, the issue inputs that can reset it with the lock released.
        let escalation =
            if role == StepRole::Builder && locked(registry).builder_escalation_pending(item) {
                let inputs = target
                    .as_ref()
                    .map_or_else(glm_escalation::Inputs::default, |t| {
                        blocking(|| glm_escalation::inputs_at(&t.0, &t.1, &t.2, item))
                    });
                let escalation = locked(registry).resolve_builder_escalation(item, &inputs);
                note_builder_escalation(item, escalation.as_ref());
                escalation
            } else {
                None
            };
        let resolved = blocking(|| {
            Self::resolve_step_relaunch(&config, request, escalation.as_ref(), relaunch.as_ref())
        });
        lap(&mut timings.resolve);
        locked(registry).note_command_resolution(role, &resolved);
        let launch = match resolved {
            Ok(launch) => launch,
            Err(refusal) => {
                // The draw excludes a role whose pool is exhausted only from
                // this registry's `RoleTick` entries (B4): record the
                // preflight's refusals there, as a token-selection death is.
                if matches!(refusal.reason, "pool_exhausted" | "no_token_pool") {
                    locked(registry).record_role_tick_pool_exhausted(role.role_name());
                }
                return Err(refuse(refusal));
            }
        };
        // A Judge step whose head's CI still runs is refused here (#15972):
        // after the launch admission (a busy seat makes no forge call), before
        // any lock, claim or session.
        let ci_gate = (role == StepRole::Judge).then(|| {
            let target = locked(registry).open_pr_listing_target();
            Box::new(blocking(|| {
                target.map_or_else(CiGateReading::default, |t| ci_pending_at_spawn(&t, item))
            }))
        });
        if let Some(head) = ci_gate.as_ref().and_then(|reading| reading.pending_head()) {
            return Err(refuse(ci_pending_refusal(item, head).with_ci_gate(ci_gate)));
        }
        let refuse = |refusal: StepRefusal| refuse(refusal.with_ci_gate(ci_gate.clone()));
        let sweep_id = generate_sweep_id(&kind);
        // Every forge call below (lock, claim, pre-claim) is made for this
        // sweep: stamp its `invoke github` spans (#13171). `blocking` stays
        // on this thread, so the thread-local holds across it.
        let _sweep =
            crate::gh_invocation::telemetry::enter_sweep(&sweep_id, Some(role.role_name()));
        let claim_cmd = {
            let reg = locked(registry);
            let held = if role.acts_on_pr() {
                reg.acquire_pr_lock(item, &sweep_id)
            } else {
                reg.acquire_lock(item, &sweep_id)
            };
            if let Err(e) = held {
                drop(reg);
                return Err(refuse(StepRefusal::new("claimed", format!("{e:#}"))));
            }
            if role.acts_on_pr() {
                reg.record_pr_lock_issue(item, request.linked_issue);
            }
            (role != StepRole::Builder && !config.skip_label_flip).then(|| {
                reg.step_claim_command(item, role, &sweep_id, launch.runtime(), lease_deferred)
            })
        };
        let mut claim = None;
        if let Some(cmd) = claim_cmd {
            let claimed = blocking(|| super::lease::run_step_claim(cmd));
            lap(&mut timings.claim);
            match claimed {
                Ok(facts) => claim = Some(facts),
                Err(refusal) => {
                    locked(registry).unwind_step_claim(item, role, &sweep_id, false);
                    return Err(refuse(refusal));
                }
            }
        }
        lap(&mut timings.claim);
        let target = request
            .cycle_grant
            .as_ref()
            .and_then(|_| locked(registry).open_pr_listing_target());
        let mut claimed = role != StepRole::Builder;
        let spawned = blocking(|| {
            request.launch_claimed(
                target.as_ref(),
                claim.as_ref().map(|_| sweep_id.as_str()),
                |nonce| {
                    let mut reg = locked(registry);
                    // A roll can pause dispatch during the preclaim or reservation.
                    // A refusal here returns the grant before releasing the lease.
                    reg.roll_gate
                        .admit(&kind)
                        .map_err(|e| StepRefusal::new("roll_paused", e))?;
                    // #18036: so can the disk hold.
                    if crate::disk_floor::is_held() {
                        return Err(super::disk_floor_refusal());
                    }
                    if role == StepRole::Builder {
                        lap(&mut timings.launch);
                        let result = reg.pre_claim_builder_step(item, &sweep_id);
                        lap(&mut timings.claim);
                        result?;
                        claimed = true;
                    }
                    // #17576: the session must find the record before its own
                    // `lease pr claim` runs, so it is written before the spawn.
                    if lease_deferred {
                        crate::pr_lease_reap::mark_deferred(
                            &reg.config.workspace_root,
                            &sweep_id,
                            u64::from(item),
                            role.as_str(),
                        )
                        .map_err(|e| {
                            StepRefusal::new(
                                "spawn_failed",
                                format!("the deferred lease record could not be written: {e}"),
                            )
                        })?;
                    }
                    reg.spawn_prepared_step(request, &sweep_id, launch, host_gate, nonce)
                },
            )
        });
        lap(&mut timings.launch);
        let (mut prepared, reservation) = match spawned {
            Ok(p) => p,
            Err(refusal) => {
                locked(registry).unwind_step_claim(item, role, &sweep_id, claimed);
                return Err(refuse(refusal));
            }
        };
        prepared.grant_reservation = reservation;
        prepared.claim = claim;
        prepared.assignment = grant.get().cloned();
        prepared.ci_gate = ci_gate;
        let (token_name, runtime, death) = blocking(|| prepared.poll());
        let finished = locked(registry).finish_step_spawn(prepared, token_name, runtime, death);
        lap(&mut timings.account);
        finished
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sweep_registry::test_support::{assert_child_wrote, fixture_registry};
    use serial_test::serial;
    use tempfile::tempdir;

    /// #18036: a hold that engages after the claim still stops the child.
    #[test]
    #[serial]
    fn a_disk_floor_hold_refuses_the_step_at_the_launch_itself() {
        use crate::disk_floor::test_override::{pin, volume};

        let dir = tempdir().unwrap();
        let (reg, record) = fixture_registry(dir.path());
        let registry = Arc::new(Mutex::new(reg));
        let request = StepSpawnRequest::new(9_202, StepRole::Doctor);
        let _pinned = pin(vec![volume("/", 1, 2, 200)]);
        crate::sweep_registry::step_issue::ON_PR_READ.set(Some(|root| {
            assert!(crate::disk_floor::evaluate(root));
        }));
        assert!(!crate::disk_floor::is_held());

        let refused = SweepRegistry::spawn_step_unlocked(&registry, &request)
            .unwrap_err()
            .downcast::<StepRefusal>()
            .unwrap();

        assert!(crate::disk_floor::is_held(), "the PR read engaged the hold");
        assert_eq!(refused.reason, crate::step_dispatch::tick::HOLD_DISK_FLOOR);
        assert!(!record.exists(), "no child may start below the floor");
        let registry = locked(&registry);
        assert!(registry.entries.is_empty());
        registry.acquire_pr_lock(request.item, "retry").unwrap();
    }

    /// Launch and track a step, then refuse a separate item whose lock is held.
    #[test]
    #[serial]
    fn the_spawn_launches_a_step_and_refuses_a_held_item() {
        let dir = tempdir().unwrap();
        let (reg, record) = fixture_registry(dir.path());
        crate::sweep_registry::test_support::write_lock_owner(
            &reg,
            9_201,
            "sweep-issue-9201-1",
            std::process::id(),
        );
        let registry = Arc::new(Mutex::new(reg));
        let outcome = SweepRegistry::spawn_step_unlocked(
            &registry,
            &StepSpawnRequest::new(9_200, StepRole::Doctor),
        )
        .unwrap();
        let recorded = assert_child_wrote(&record, &format!("LOOM_SWEEP_ID={}", outcome.sweep_id));
        assert!(recorded.contains("arg: /loom:doctor 9200"), "{recorded}");
        let refused = SweepRegistry::spawn_step_unlocked(
            &registry,
            &StepSpawnRequest::new(9_201, StepRole::Curator),
        )
        .unwrap_err()
        .downcast::<StepRefusal>()
        .unwrap();
        assert_eq!(refused.reason, "claimed");
        let mut reg = registry.lock().unwrap();
        assert!(matches!(
            reg.entries[&outcome.sweep_id].kind,
            SweepKind::Step {
                item: 9_200,
                role: StepRole::Doctor
            }
        ));
        let ids: Vec<String> = reg.entries.keys().cloned().collect();
        for id in ids {
            let _ = reg.cancel(&id, Duration::from_millis(50));
        }
    }

    /// #17447: a granted Doctor step spends its grant through the forge, once
    /// it holds the PR's lease. A registry with no listing target can verify
    /// nothing, so the step is refused before any launch and the grant is
    /// unspent: the same request is refused the same way again, and no
    /// child ever carried `--cycle-grant`.
    #[test]
    #[serial]
    fn a_granted_doctor_step_without_a_listing_target_is_refused_before_the_launch() {
        let dir = tempdir().unwrap();
        let (reg, record) = fixture_registry(dir.path());
        let registry = Arc::new(Mutex::new(reg));
        let mut request = StepSpawnRequest::new(9_400, StepRole::Doctor);
        request.cycle_grant = Some(crate::champion_hold::doctor_grant::Grant {
            head: "1".repeat(40),
            scope: "the bias relay only".into(),
            id: 7,
            by: "rjwalters".into(),
            at: 2,
        });
        for _ in 0..2 {
            let refused = SweepRegistry::spawn_step_unlocked(&registry, &request)
                .unwrap_err()
                .downcast::<StepRefusal>()
                .unwrap();
            assert_eq!(refused.reason, "grant_unverified", "{refused}");
        }
        assert!(
            !registry
                .lock()
                .unwrap()
                .entries
                .values()
                .any(|e| matches!(e.kind, SweepKind::Step { item: 9_400, .. })),
            "nothing launched"
        );
        let log = std::fs::read_to_string(&record).unwrap_or_default();
        assert!(!log.contains("--cycle-grant"), "{log}");
    }

    /// #12298: concurrent spawns in two repos' registries launch through the
    /// host-wide gate, at least the stagger apart; a serial spawn does not
    /// touch it.
    #[test]
    #[serial]
    fn concurrent_spawns_in_two_registries_launch_the_stagger_apart() {
        use super::super::launch_gate::HOST_LAUNCH_GATE;
        let gap = Duration::from_millis(400);
        let dirs = [tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap()];
        let registries: Vec<Arc<Mutex<SweepRegistry>>> = dirs
            .iter()
            .map(|d| {
                let (mut reg, _) = fixture_registry(d.path());
                reg.set_dispatch_stagger(gap);
                Arc::new(Mutex::new(reg))
            })
            .collect();

        // Serial, in a third registry (so neither concurrent registry has a
        // stagger of its own to wait out): the gate is not used.
        let before = HOST_LAUNCH_GATE.last_launch();
        let serial = SweepRegistry::spawn_step_unlocked(
            &registries[2],
            &StepSpawnRequest::new(9_300, StepRole::Doctor),
        )
        .unwrap();
        assert_eq!(HOST_LAUNCH_GATE.last_launch(), before);

        // Concurrent: two launches at once, one per registry. Each is
        // recorded by the gate as it starts; the second waits out the gap.
        let started = std::time::Instant::now();
        let launches: Vec<std::time::Instant> = std::thread::scope(|s| {
            let handles: Vec<_> = registries[..2]
                .iter()
                .zip([9_301u32, 9_302])
                .map(|(registry, item)| {
                    s.spawn(move || {
                        let mut timings = StepSpawnTimings::default();
                        SweepRegistry::spawn_step_unlocked_timed(
                            registry,
                            &StepSpawnRequest::new(item, StepRole::Curator),
                            &mut timings,
                            true,
                        )
                        .unwrap();
                        timings
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            vec![HOST_LAUNCH_GATE.last_launch().unwrap()]
        });
        // The last launch through the gate started at least one gap after
        // the first (which started no earlier than `started`).
        assert!(
            launches[0].duration_since(started) >= gap,
            "second launch {:?} after the round began",
            launches[0].duration_since(started)
        );

        for registry in &registries {
            let mut reg = registry.lock().unwrap();
            let ids: Vec<String> = reg.entries.keys().cloned().collect();
            for id in ids {
                let _ = reg.cancel(&id, Duration::from_millis(50));
            }
        }
        drop(serial);
    }
}
