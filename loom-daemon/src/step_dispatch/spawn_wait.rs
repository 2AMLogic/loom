//! How long a step tick waits on its spawns (#14560).
//!
//! One spawn attempt has no bound of its own: a contained draw tries every
//! eligible seat in turn, and each preparation is a container exec that may
//! fetch. On loom-crew-8 (v0.20.165, 2026-12-22) one attempt took ten minutes
//! to choose its runtime; the tick waited with it, so no repo was listed,
//! drawn or counted meanwhile, and the Fleet queue count aged 667 s.
//!
//! The tick therefore stops waiting, and only the waiting changes. An attempt
//! still running when the wait ends keeps its thread and finishes as it would
//! have: same admission, claim, launch and record. Until it does, later ticks
//! count its slot as taken and hold its workspace out of the draw, so the
//! "never two spawns in one repo at once" rule (#12298) holds across ticks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::tick::SpawnResult;
use crate::step_role::StepRole;
use crate::sweep_registry::step_spawn::StepSpawnRequest;

/// The queue rows' `detail` while an attempt is still running: on the item it
/// is for, and on its workspace's items in later ticks.
pub const SPAWN_PENDING: &str = "spawn_pending";
/// The `loom.dispatch.spawn_hold` of a tick whose wait ended.
pub const HOLD_SPAWN_WAIT: &str = "spawn_wait";

/// The bounds of one tick's wait. Together they keep the spawn phase to 150 s,
/// half the Fleet's 300 s count-age target; the other half covers the next
/// tick's 90 s gather and its pre-dispatch work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnWait {
    /// No round starts once the draw has run this long.
    pub phase: Duration,
    /// A round that did start is waited on at least this long, so an ordinary
    /// spawn begun late in the phase still answers its own tick.
    pub round: Duration,
}

impl Default for SpawnWait {
    fn default() -> Self {
        Self {
            phase: Duration::from_secs(120),
            round: Duration::from_secs(30),
        }
    }
}

/// One attempt whose thread is still running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub root: PathBuf,
    pub item: u32,
    pub role: StepRole,
    pub started: Instant,
    /// Its tick went on without it.
    left: bool,
}

#[derive(Debug, Default)]
struct State {
    next_id: u64,
    running: BTreeMap<u64, Running>,
}

/// The attempts in flight, shared between the ticks and the attempts' threads.
#[derive(Debug, Clone, Default)]
pub struct SpawnsInFlight(Arc<Mutex<State>>);

impl SpawnsInFlight {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Track an attempt from before its thread starts until the returned
    /// guard is settled or dropped (a panic included).
    #[must_use]
    pub fn begin(&self, root: &Path, request: &StepSpawnRequest) -> Attempt {
        let mut state = self.state();
        let id = state.next_id;
        state.next_id += 1;
        state.running.insert(
            id,
            Running {
                root: root.to_path_buf(),
                item: request.item,
                role: request.role,
                started: Instant::now(),
                left: false,
            },
        );
        Attempt {
            spawns: self.clone(),
            id,
        }
    }

    /// The tick stops waiting for attempt `id`.
    pub fn leave(&self, id: u64) {
        if let Some(run) = self.state().running.get_mut(&id) {
            run.left = true;
            log::warn!(
                "work_finder: {} step on #{} in {} is still spawning after {}s; the tick goes on \
                 without it (#14560)",
                run.role,
                run.item,
                run.root.display(),
                run.started.elapsed().as_secs()
            );
        }
    }

    /// Every attempt running now.
    #[must_use]
    pub fn running(&self) -> Vec<Running> {
        self.state().running.values().cloned().collect()
    }
}

/// One tracked attempt, owned by the thread that runs it.
#[derive(Debug)]
pub struct Attempt {
    spawns: SpawnsInFlight,
    pub id: u64,
}

impl Attempt {
    /// The attempt came to `result`. Its registry already has the entry of a
    /// step that spawned, so its slot is never uncounted. An outcome its tick
    /// did not wait for is logged, since no tick report will carry it.
    pub fn settle(self, result: &SpawnResult) {
        let Some(run) = self.spawns.state().running.remove(&self.id) else {
            return;
        };
        if run.left {
            let outcome = match result {
                SpawnResult::Spawned => "spawned",
                SpawnResult::Refused(reason) => reason,
                SpawnResult::Pending => SPAWN_PENDING,
            };
            log::info!(
                "work_finder: {} step on #{} in {} settled after {}s, past its tick: {outcome} \
                 (#14560)",
                run.role,
                run.item,
                run.root.display(),
                run.started.elapsed().as_secs()
            );
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.spawns.state().running.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn begin(spawns: &SpawnsInFlight, item: u32) -> Attempt {
        spawns.begin(Path::new("/repo"), &StepSpawnRequest::new(item, StepRole::Judge))
    }

    #[test]
    fn an_attempt_is_in_flight_until_it_settles_or_its_thread_dies() {
        let spawns = SpawnsInFlight::default();
        let (settles, panics) = (begin(&spawns, 1), begin(&spawns, 2));
        spawns.leave(settles.id);
        let seen: Vec<_> = spawns.running().iter().map(|r| (r.item, r.left)).collect();
        assert_eq!(seen, [(1, true), (2, false)]);

        settles.settle(&SpawnResult::Spawned);
        assert_eq!(spawns.running().len(), 1);
        let died = std::thread::spawn(move || {
            let _attempt = panics;
            panic!("fixture");
        })
        .join();
        assert!(died.is_err());
        assert!(spawns.running().is_empty(), "a dead attempt holds no slot and no workspace");
    }

    /// The bound the count-age target depends on.
    #[test]
    fn the_wait_leaves_half_the_count_age_target_to_the_next_gather() {
        let wait = SpawnWait::default();
        assert!(wait.phase + wait.round <= Duration::from_secs(150));
    }
}
