//! The registry side of the step-outcome ledger (#11900; design: #11894 §5).
//!
//! [`crate::step_dispatch::outcome_ledger`] decides; this applies. One call
//! per finished step, [`SweepRegistry::record_step_outcome`]:
//!
//! | Effect | Applied here as |
//! |---|---|
//! | `Advance` | the item's local history and cooldowns are dropped; a Champion verdict also removes its step's forge ladder |
//! | `Landed` | the same, plus the #11853 landed cooldown on the issue and a 24 h Builder cooldown on `(item, builder)` |
//! | `Cooldown` | the window |
//! | `FastFailLadder` (Builder steps only) | [`SweepRegistry::charge_fast_failure`] (the #11854 ladder and park), and the ladder's window mirrored onto `(item, step)`. A `memory_ceiling` failure (#16273) takes it however long it ran, under its class `memory-ceiling: MemoryMax=…, peak=…`, and the park comment names both |
//! | `FastFailWindow` (every other step: PR steps, Curator, Champion promotion) | the ledger's own doubling window; **no** forge write: the park's release restores `loom:issue`, which is only right for an issue Builder was building (#11969) |
//! | `ForgeLadder` | the next rung written to the item's body ([`reeval_ladder::record`]), its due time mirrored locally (capped at 24 h). When the write fails, that rung's window is held locally (persisted, restored on restart) and the run counts toward the repeat cap (#12516) |
//! | `Redraw` | counted; a second in a row on the pair arms the ledger's doubling refusal cooldown, host-local (#11909, #11969) |
//! | `Reclassify` | nothing for the first; a second identical state refusal in a row arms the ledger's doubling refusal cooldown, host-local, not broadcast (#11909). Not a repeat-cap run |
//! | `Uncharged` (a launch its provider refused: exhausted #13966, rate-limited #16599) | nothing: no window, no streak, no run |
//! | `Failed` (slow) | counted toward the repeat cap |
//!
//! A Builder step that arms the repeat cap also gets one marked comment on
//! its issue giving the reason and release time ([`super::step_cap_notice`], #12500).
//!
//! A Builder step's `noop` also feeds the issue's no-op hold (#12024,
//! [`SweepRegistry::note_builder_step_noop`]). The ledger's own history
//! cannot bound a promote / Builder-no-op cycle: Champion's promotion is a
//! verdict, and a verdict clears every step's history and cooldown on the
//! item. The hold's streak lives outside the ledger, is counted on this host, and survives the promotion (the fingerprint ignores the
//! `loom:curated` / `loom:issue` lane churn), so the third no-op on an
//! unchanged issue parks it on `loom:blocked` + a `no-op hold` park record,
//! which the step draw passes (`Blocked`) until its fingerprint changes.
//!
//! #16802: a Builder attempt that ran on the GLM route and failed also counts
//! toward the issue's streak of such failures
//! ([`crate::step_dispatch::glm_escalation`]), whatever its effect above —
//! a provider refusal the ledger charges nothing still counts. From the
//! second failure the issue's next Builder draw is pinned to Codex; a draw
//! that finds no Codex seat is refused `codex_unavailable`, which cools the
//! pair for the refusal cooldown like a pool gate, never the doubling
//! admission streak.
//!
//! The ledger's runs and windows are mirrored to [`STEP_LEDGER_FILE`] in the
//! workspace's logs directory after every change and reloaded when the
//! registry is built (#12251), so a restart or roll keeps the repeat cap's
//! history and this host's own windows.
//!

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::{SweepRegistry, LANDED_COOLDOWN};

/// The ledger's durable part in the workspace's logs directory (#12251).
pub const STEP_LEDGER_FILE: &str = "step-ledger.json";
use crate::step_dispatch::outcome_ledger::{
    CooldownCause, Effect, LedgerCounters, OutcomeClass, PersistedPair, Recorded, StepCooldowns,
    StepOutcome, RATE_LIMITED,
};
use crate::step_dispatch::rate_limit_retry::RelaunchPlan;
use crate::step_dispatch::reeval_ladder::{self, BodyForge};
use crate::step_role::StepRole;

/// One finished step, as the reaper hands it to the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRun {
    /// The number the step ran on (the PR for a PR step).
    pub item: u32,
    pub step: StepRole,
    /// The step's sweep id (the fast-fail ladder's no-op carve-out reads it).
    pub sweep_id: String,
    /// The classified outcome (`outcome_ledger::classify`).
    pub outcome: StepOutcome,
    /// How long the session ran.
    pub ran_for: Duration,
    /// The reaper's failure class, when it has one; the outcome's reason
    /// otherwise.
    pub failure_class: Option<String>,
    /// How the attempt ended and where its output is (#15413); `None` for a
    /// run the daemon has no process evidence for (a spawn-time refusal).
    pub attempt: Option<super::step_spawn::ended::AttemptEvidence>,
    /// #16802: the issue inputs a step that may count as a failed GLM-route
    /// Builder attempt ran against, read with the registry lock released;
    /// `None` for every other run.
    pub inputs: Option<crate::step_dispatch::glm_escalation::Inputs>,
}

impl StepRun {
    /// The route the attempt ran on, when its launch reported one (#16802).
    #[must_use]
    pub fn runtime(&self) -> Option<&str> {
        self.attempt.as_ref().and_then(|a| a.runtime.as_deref())
    }
}

impl SweepRegistry {
    /// Record a finished step's outcome and apply its effect (module doc).
    /// `forge` reads and writes the item's body for the Champion ladder.
    pub fn record_step_outcome<F: BodyForge + ?Sized>(
        &mut self,
        run: &StepRun,
        forge: &mut F,
    ) -> Recorded {
        let now = Utc::now();
        let (item, step) = (run.item, run.step);
        let rec = self
            .step_ledger
            .record(item, step, &run.outcome, run.ran_for, now);
        if let Some(inputs) = &run.inputs {
            // #16802: a failed GLM-route Builder attempt counts toward the
            // issue's Codex pin.
            self.step_ledger
                .note_glm_failure(item, step, run.runtime(), &run.outcome, inputs);
            log::info!(
                "step_ledger: #{item} builder step ended {} {} on {}; GLM failure streak {}",
                run.outcome.class.as_str(),
                run.outcome.reason,
                run.runtime().unwrap_or("an unreported runtime"),
                self.step_ledger
                    .glm_streak(item)
                    .map_or(0, |streak| streak.failures)
            );
        }
        if step == StepRole::Builder && run.outcome.class == OutcomeClass::Noop {
            self.note_builder_step_noop(item, &run.sweep_id, &run.outcome.reason);
        }
        if step == StepRole::Builder
            && matches!(run.outcome.class, OutcomeClass::Noop | OutcomeClass::Failed)
        {
            self.note_builder_outcome(run);
        }
        if step == StepRole::Builder && rec.repeat_capped {
            if let Some(until) = self.step_ledger.cooling_until(item, step, now) {
                self.note_builder_cap(item, until, now);
            }
        }
        self.record_relaunch_outcome(run, now);
        let champion = step.role_name() == "champion";
        if matches!(rec.effect, Effect::Advance | Effect::Landed) && champion {
            if let Err(e) = reeval_ladder::clear(forge, item, step) {
                log::warn!("step_ledger: clearing the re-evaluation ladder on #{item}: {e}");
            }
        }
        let mut capped = rec.repeat_capped;
        match rec.effect {
            Effect::Landed => {
                self.arm_landed_cooldown(item, LANDED_COOLDOWN);
            }
            Effect::FastFailLadder => {
                let class = run
                    .failure_class
                    .clone()
                    .unwrap_or_else(|| run.outcome.reason.clone());
                self.charge_fast_failure(&run.sweep_id, item, &class, false);
                if let Some(until) = self.dispatch_backoff_until(item, now) {
                    self.step_ledger
                        .arm(item, step, until, CooldownCause::FastFail, now);
                }
            }
            Effect::ForgeLadder => match reeval_ladder::record(
                forge,
                item,
                step,
                now,
                run.outcome.evaluated_head.as_deref(),
                run.attempt.as_ref().and_then(|a| a.hold_observation),
            ) {
                Ok(r) => {
                    // #16798: a PR's rung names the head it was written at.
                    let head = r.head.as_deref().unwrap_or("-");
                    log::info!(
                        "step_ledger: #{item} {step} re-evaluation ladder rung {} until {} (head {head})",
                        r.rung,
                        r.next
                    );
                    self.step_ledger.mirror_ladder(item, &r, now);
                }
                // A failed write (#12516): hold the rung the marker would
                // have got, locally and across a restart, and count the run
                // toward the repeat cap, so a write that keeps failing (a
                // forge rate limit on every held item at once) cannot loop
                // the item at the first rung.
                Err(e) => {
                    log::warn!(
                        "step_ledger: writing the re-evaluation ladder on #{item}: {e}; \
                         holding rung {} locally until {}",
                        e.attempted.rung,
                        e.attempted.next
                    );
                    self.step_ledger.arm(
                        item,
                        step,
                        e.attempted.next,
                        CooldownCause::ForgeLadderFallback,
                        now,
                    );
                    capped |= self.step_ledger.count_failed_ladder_write(item, step, now);
                }
            },
            Effect::Redraw => {
                log::info!(
                    "step_ledger: #{item} {step} claim lost to a peer (count {})",
                    self.step_ledger.counters().claim_lost
                );
            }
            Effect::Advance
            | Effect::Cooldown(_)
            | Effect::FastFailWindow
            | Effect::Reclassify
            | Effect::Uncharged
            | Effect::Failed => {}
        }
        let cooling_until = self.step_ledger.cooling_until(item, step, now);
        self.persist_step_ledger();
        Recorded {
            cooling_until,
            repeat_capped: capped,
            ..rec
        }
    }

    /// A Builder step on `item` was refused because the issue's work already
    /// landed (#12251, `work_finder::landed_prefilter::landed_at_spawn`): the
    /// issue's landed cooldown (fleet-wide, every consumer) and a
    /// [`LANDED_COOLDOWN`] Builder window on `(item, builder)`, so this host
    /// does not draw the Builder again while Curator decides. Curator's
    /// verdict on the item lifts the window, as every verdict does.
    pub fn hold_landed_builder(&mut self, item: u32) {
        let now = Utc::now();
        self.arm_landed_cooldown(item, LANDED_COOLDOWN);
        self.step_ledger.clear_relaunch(item, StepRole::Builder);
        let until = now
            + chrono::Duration::from_std(LANDED_COOLDOWN)
                .unwrap_or_else(|_| chrono::Duration::hours(6));
        self.step_ledger
            .arm(item, StepRole::Builder, until, CooldownCause::Landed, now);
        self.persist_step_ledger();
    }

    /// The captain refused `(item, step)` as cooling down for `hold_secs`
    /// (#12704): arm the same window here, so the next ticks' draw drops the
    /// pair (`Exclusion::CoolingDown`) instead of asking the captain again.
    /// Host-local, not broadcast: the captain already answers every host.
    /// Keep the captain's hold provenance so an upgraded worker can retry
    /// a worker-caused hold immediately.
    pub fn arm_captain_hold(
        &mut self,
        item: u32,
        step: StepRole,
        hold_secs: u32,
        inputs: Option<&crate::fleet_dispatch::table::Inputs>,
        refusal: Option<&crate::fleet_dispatch::worker::Refusal>,
    ) {
        let now = Utc::now();
        let secs = i64::from(hold_secs);
        if secs == 0 {
            return;
        }
        self.step_ledger.cache_captain(
            item,
            step,
            now + chrono::Duration::seconds(secs),
            inputs.and_then(|i| i.fingerprint.claim_revision(&i.kind)),
            refusal.and_then(|r| r.hold_kind),
            refusal.and_then(|r| r.hold_daemon_version),
            now,
        );
        self.persist_step_ledger();
    }

    fn step_ledger_path(&self) -> std::path::PathBuf {
        self.config.logs_dir().join(STEP_LEDGER_FILE)
    }

    /// Reload the ledger's durable part (#12251) from the workspace's logs
    /// directory: called once, when the registry is built. A missing or
    /// unreadable file is an empty ledger, as before #12251.
    pub(super) fn restore_step_ledger(&mut self) {
        let path = self.step_ledger_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        // Entry by entry, so one entry this build cannot decode (a cause added
        // by a newer daemon) does not discard the rest (#12524).
        let entries: Vec<serde_json::Value> = match serde_json::from_str(&raw) {
            Ok(entries) => entries,
            Err(e) => {
                log::warn!("step_ledger: ignoring unreadable {}: {e}", path.display());
                return;
            }
        };
        let pairs: Vec<PersistedPair> = entries
            .into_iter()
            .filter_map(|v| match serde_json::from_value(v) {
                Ok(pair) => Some(pair),
                Err(e) => {
                    log::warn!(
                        "step_ledger: skipping undecodable entry in {}: {e}",
                        path.display()
                    );
                    None
                }
            })
            .collect();
        let count = pairs.len();
        self.step_ledger.restore(pairs, Utc::now());
        self.step_ledger_persisted = raw;
        if count > 0 {
            log::info!(
                "step_ledger: restored {count} (item, step) pair(s) from {}",
                path.display()
            );
        }
    }

    /// Mirror the ledger's durable part to disk (#12251), skipped when it is
    /// unchanged. Best-effort: a failed write leaves the last good file.
    pub(super) fn persist_step_ledger(&mut self) {
        let Ok(json) = serde_json::to_string(&self.step_ledger.persisted(Utc::now())) else {
            return;
        };
        if json == self.step_ledger_persisted {
            return;
        }
        let path = self.step_ledger_path();
        let written = crate::fs_util::write_atomic(
            &path,
            json.as_bytes(),
            crate::fs_util::AtomicOpts::default(),
        );
        match written {
            Ok(()) => self.step_ledger_persisted = json,
            Err(e) => log::debug!("step_ledger: could not persist {}: {e}", path.display()),
        }
    }

    /// Publish `step.item.{N}.ended` for a finished step (#12152): the
    /// step's terminal event on the bus, carrying the ledger's
    /// classification. A step emits no `sweep.issue.{N}.exited`, so this is
    /// what the safehouse merged-PR reporter reads to report a merged PR
    /// (`safehouse::reporter::host_merge_hint` decides which ends
    /// qualify). Called once per ended step by the settle pass, never for a
    /// spawn-time refusal (`record_refusal`: no session ran). A no-op without
    /// a bus.
    pub fn emit_step_ended(&self, run: &StepRun) {
        self.emit_event(crate::types::Event::StepEnded {
            item: run.item,
            role: run.step,
            class: run.outcome.class.as_str().to_string(),
            reason: run.outcome.reason.clone(),
            ran_for_sec: i64::try_from(run.ran_for.as_secs()).unwrap_or(i64::MAX),
            repo: None,
        });
    }

    /// Feed a Builder step's `noop` on issue `item` to the no-op hold
    /// (#12024): the fleet-wide streak, and the `loom:blocked` park at the
    /// threshold. A `noop` that waited on something outside the item
    /// (`ci_pending`) is not a loop. Counted once per dispatch: a step that
    /// also self-reported over IPC (`noop-cooldown record`) carries the same
    /// sweep id, and the hold counts a sweep id once.
    pub(crate) fn note_builder_step_noop(&mut self, item: u32, sweep_id: &str, reason: &str) {
        if crate::step_dispatch::outcome_ledger::EXTERNAL_WAIT_NOOPS.contains(&reason) {
            return;
        }
        let sweep = (!sweep_id.is_empty()).then_some(sweep_id);
        self.note_noop_for_hold(item, sweep, Some(reason));
    }

    /// #17691: `item`'s base conflict is gone; end this host's wait for it.
    pub(crate) fn clear_conflict_wait(&mut self, item: u32) {
        if self
            .step_ledger
            .clear_noop_wait(item, StepRole::ChampionMerge)
        {
            self.persist_step_ledger();
        }
    }

    /// The draw's query at `now`: this host's ledger. The cutover adds the forge
    /// ladder's due times ([`reeval_ladder::due`]) from the listing's bodies.
    #[must_use]
    pub fn step_cooldowns(&self, now: DateTime<Utc>) -> StepCooldowns {
        self.step_ledger.snapshot(now)
    }

    /// The draw's local cooldowns, with ladder mirrors scoped to the listed PR heads.
    #[must_use]
    pub fn step_cooldowns_at_heads(
        &self,
        now: DateTime<Utc>,
        heads: &HashMap<u32, String>,
    ) -> StepCooldowns {
        self.step_ledger.snapshot_at_heads(now, heads)
    }

    pub(crate) fn draw_cooldowns(
        &self,
        now: DateTime<Utc>,
        gathered: &crate::step_dispatch::gather::Gathered,
    ) -> StepCooldowns {
        gathered.cooldowns(&self.step_ledger, now)
    }

    /// The ledger's counters.
    #[must_use]
    pub fn step_ledger_counters(&self) -> &LedgerCounters {
        self.step_ledger.counters()
    }

    /// #16802: whether `item`'s streak of failed GLM-route Builder attempts
    /// reached the threshold, so its next Builder draw asks the forge for the
    /// issue's inputs ([`Self::resolve_builder_escalation`]).
    pub(crate) fn builder_escalation_pending(&self, item: u32) -> bool {
        self.step_ledger.glm_escalation_pending(item)
    }

    /// #16802: the Codex pin of `item`'s next Builder draw, given the issue's
    /// inputs `now`: `None` while the streak is under the threshold, or when
    /// the inputs moved since the last counted failure (the streak is then
    /// reset, and GLM draws the issue again).
    pub(crate) fn resolve_builder_escalation(
        &mut self,
        item: u32,
        now: &crate::step_dispatch::glm_escalation::Inputs,
    ) -> Option<crate::step_dispatch::glm_escalation::Escalation> {
        let escalation = self.step_ledger.resolve_glm_escalation(item, now);
        self.persist_step_ledger();
        escalation
    }

    /// Drop the ledger's lapsed entries (each reaper tick).
    pub fn prune_step_ledger(&mut self) {
        self.step_ledger.prune(Utc::now());
        self.persist_step_ledger();
    }

    /// A pre-spawn refusal still takes its ordinary ledger cooldown, but no
    /// session consumed the pending relaunch or its runtime budget.
    fn record_relaunch_outcome(&mut self, run: &StepRun, now: DateTime<Utc>) {
        let Some(attempt) = &run.attempt else { return };
        let (item, step) = (run.item, run.step);
        let rate_limited =
            run.outcome.class == OutcomeClass::Refused && run.outcome.reason == RATE_LIMITED;
        if let Some(cooldown) = attempt.rate_limit.as_ref().filter(|_| rate_limited) {
            let until = self.step_ledger.arm_rate_limit_retry(
                item,
                step,
                attempt.runtime.as_deref(),
                cooldown,
                now,
            );
            log::info!(
                "step_ledger: #{item} {step} rate-limited on {}; its relaunch waits until \
                 {until} for key {} (#16601)",
                attempt
                    .runtime
                    .as_deref()
                    .unwrap_or("an unreported runtime"),
                cooldown.key
            );
        } else {
            self.step_ledger.clear_relaunch(item, step);
        }
    }

    /// #16601: how `(item, step)`'s next launch is placed, when a
    /// rate-limited end left a relaunch the pair is still waiting for;
    /// `None` for an ordinary draw. Read by the spawn, under the lock.
    #[must_use]
    pub(crate) fn step_relaunch(&self, item: u32, step: StepRole) -> Option<RelaunchPlan> {
        self.step_ledger
            .relaunch(item, step, Utc::now())
            .map(|relaunch| relaunch.plan())
    }

    /// Seconds until the host may attempt its pending relaunch again.
    pub(crate) fn relaunch_wait_secs(&self, item: u32, step: StepRole) -> Option<u64> {
        let now = Utc::now();
        self.step_ledger.relaunch(item, step, now)?;
        let until = self
            .step_ledger
            .cooling_until(item, step, now)
            .unwrap_or(now);
        Some(u64::try_from(until.timestamp() - now.timestamp()).unwrap_or(0))
    }

    /// #16601: end `(item, step)`'s pending relaunch without running it —
    /// no runtime that can see the refused launch's worktree could take the
    /// step, so the refusal takes the ordinary unavailable-runtime handling
    /// and the worktree is left as it is. The window in force stands.
    pub(crate) fn abandon_rate_limit_retry(&mut self, item: u32, step: StepRole) {
        if self.step_ledger.clear_relaunch(item, step) {
            log::info!(
                "step_ledger: #{item} {step} rate-limit retry abandoned: no runtime that can see \
                 its worktree could take the relaunch (#16601)"
            );
            self.persist_step_ledger();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "step_ledger_tests.rs"]
mod tests;
