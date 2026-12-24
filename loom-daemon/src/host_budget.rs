//! One host budget (#17548): step dispatch and the role runner share every
//! slot of one ceiling.
//!
//! Before this, the two dispatchers admitted independently: the step tick
//! subtracted the registries' occupancy from `maxConcurrent`, and the role
//! runner held its own, smaller ceiling over its own in-progress set. Together
//! they could run more agents than the configured work-finder ceiling, and
//! neither could see the other's count. Now both take a slot here, under one
//! lock, against one number:
//!
//! - **The ceiling** is the work finder's `maxConcurrent`, resolved by its own
//!   resolver from the daemon's primary workspace (env > `hyperparameters` >
//!   `autonomous.workFinder.maxConcurrent` > the compiled fallback of 3). No
//!   slot is reserved for either dispatcher: under a sustained step backlog
//!   the steps may fill every slot, and a role is refused until one frees.
//! - **Steps** are counted live: the daemon registers a sampler over its
//!   registries, the same occupancy reading the step tick takes. A spawn the
//!   tick admitted but has not yet claimed holds a *reservation*
//!   ([`HostBudget::reserve_step`]) until its claim lands or fails, so a role
//!   cannot take the slot it is about to use.
//! - **Role runs** are the budget's own set, one `(root, role)` each
//!   ([`HostBudget::admit_role`]), held for the run's lifetime and released
//!   on every exit path. A roll-resumed run joins the set unbounded (it
//!   already had its slot) and still counts.
//!
//! Every admission compares `steps + reservations + roles` with the ceiling
//! under the one lock, so a step and a role racing for the last slot admit at
//! most one of them, whatever order they arrive in and whatever a tick's
//! earlier snapshot said.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::work_finder::DEFAULT_WORK_FINDER_MAX_CONCURRENT;

/// One role run: the workspace it runs for and its role.
pub type RoleKey = (PathBuf, &'static str);

/// Reads the steps every registry of this daemon runs now. The daemon
/// registers the work finder's own occupancy reading; without one (a CLI
/// process, a test) no step counts.
pub type StepSampler = Arc<dyn Fn() -> usize + Send + Sync>;

struct State {
    /// The effective ceiling, `N`.
    ceiling: usize,
    /// The `N` the startup line or the last change line announced.
    announced: Option<usize>,
    /// Slots held by admitted step spawns whose claim has not landed yet.
    reservations: usize,
    /// The role runs in flight.
    roles: HashSet<RoleKey>,
}

/// The host's one concurrency budget, shared by step dispatch and the role
/// runner.
pub struct HostBudget {
    state: Mutex<State>,
    steps: OnceLock<StepSampler>,
}

impl std::fmt::Debug for HostBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state();
        f.debug_struct("HostBudget")
            .field("ceiling", &state.ceiling)
            .field("reservations", &state.reservations)
            .field("roles", &state.roles)
            .finish()
    }
}

/// Why a role run was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleRefusal {
    /// A run of this `(root, role)` is already in flight.
    InProgress,
    /// The shared ceiling is full. `active` counts steps, reservations and
    /// role runs together.
    Ceiling { active: usize, ceiling: usize },
    /// The role holds its per-role budget, though the ceiling has room.
    RoleBudget { active: usize, budget: usize },
}

/// A step slot held by an admitted spawn until its claim lands or fails.
/// Dropping it releases the slot on every path, a panic included.
#[derive(Debug)]
pub struct StepReservation(Arc<HostBudget>);

impl Drop for StepReservation {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.reservations = state.reservations.saturating_sub(1);
    }
}

impl HostBudget {
    /// A budget at the compiled fallback, for a process that never publishes
    /// a ceiling.
    #[must_use]
    pub fn new(ceiling: usize) -> Self {
        Self {
            state: Mutex::new(State {
                ceiling,
                announced: None,
                reservations: 0,
                roles: HashSet::new(),
            }),
            steps: OnceLock::new(),
        }
    }

    /// A budget at the compiled fallback of 3.
    #[must_use]
    pub fn fallback() -> Self {
        Self::new(DEFAULT_WORK_FINDER_MAX_CONCURRENT)
    }

    /// Read the steps through `sampler`. The daemon registers it once at
    /// startup; a later registration is refused.
    pub fn register_steps(&self, sampler: StepSampler) -> bool {
        self.steps.set(sampler).is_ok()
    }

    /// Publish the ceiling resolved from the daemon's primary workspace, with
    /// the work finder's own precedence. Returns the effective number.
    pub fn publish(&self, primary_root: &Path) -> usize {
        let config = crate::work_finder::read_work_finder_config(primary_root);
        let n = crate::work_finder::ConfiguredMax::resolve(&config).value;
        self.set_ceiling(n);
        n
    }

    /// Publish the effective ceiling. The first publication is the startup
    /// line and every later change of the number is one line; a repeated
    /// value is silent.
    pub fn set_ceiling(&self, n: usize) {
        let mut state = self.state();
        if state.announced == Some(n) {
            state.ceiling = n;
            return;
        }
        state.ceiling = n;
        state.announced = Some(n);
        drop(state);
        log::info!("host_budget: one host budget = {n}");
    }

    /// The effective ceiling.
    #[must_use]
    pub fn ceiling(&self) -> usize {
        self.state().ceiling
    }

    /// The steps the registries run now.
    #[must_use]
    pub fn step_occupancy(&self) -> usize {
        self.steps.get().map_or(0, |sample| sample())
    }

    /// Every slot in use: steps, reservations and role runs.
    #[must_use]
    pub fn occupancy(&self) -> usize {
        self.lock(|state, steps| steps + state.reservations + state.roles.len())
    }

    /// The role runs in flight across every workspace.
    #[must_use]
    pub fn role_count(&self) -> usize {
        self.state().roles.len()
    }

    /// The role runs in flight per role.
    #[must_use]
    pub fn role_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for (_, role) in &self.state().roles {
            *counts.entry(*role).or_insert(0) += 1;
        }
        counts
    }

    /// Whether no slot is free.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.lock(|state, steps| steps + state.reservations + state.roles.len() >= state.ceiling)
    }

    /// Reserve a slot for a step spawn. `None` when the budget is full: a
    /// role, an earlier reservation or a step the tick has not seen took it.
    pub fn reserve_step(self: &Arc<Self>) -> Option<StepReservation> {
        self.lock(|state, steps| {
            if steps + state.reservations + state.roles.len() >= state.ceiling {
                return false;
            }
            state.reservations += 1;
            true
        })
        .then(|| StepReservation(Arc::clone(self)))
    }

    /// Admit `(root, role)` against the shared ceiling and `role`'s own
    /// budget, under the one lock. The caller holds the key for the run and
    /// releases it with [`Self::release_role`].
    pub fn admit_role(
        &self,
        root: PathBuf,
        role: &'static str,
        role_budget: usize,
    ) -> Result<(), RoleRefusal> {
        let key = (root, role);
        self.lock(|state, steps| {
            if state.roles.contains(&key) {
                return Err(RoleRefusal::InProgress);
            }
            let active = steps + state.reservations + state.roles.len();
            if active >= state.ceiling {
                return Err(RoleRefusal::Ceiling {
                    active,
                    ceiling: state.ceiling,
                });
            }
            let role_active = state.roles.iter().filter(|(_, r)| *r == role).count();
            if role_active >= role_budget {
                return Err(RoleRefusal::RoleBudget {
                    active: role_active,
                    budget: role_budget,
                });
            }
            state.roles.insert(key);
            Ok(())
        })
    }

    /// Join the role set without a ceiling check: a roll-resumed run already
    /// held its slot, and must still count. `None` when the run is in flight.
    pub fn take_role_unbounded(&self, root: PathBuf, role: &'static str) -> bool {
        self.state().roles.insert((root, role))
    }

    /// End the role run `key`.
    pub fn release_role(&self, key: &RoleKey) {
        self.state().roles.remove(key);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `f` under the one admission lock, with the steps sampled inside
    /// it: a step that lands between a reading and the check would otherwise
    /// be admitted twice.
    fn lock<T>(&self, f: impl FnOnce(&mut State, usize) -> T) -> T {
        let mut state = self.state();
        let steps = self.steps.get().map_or(0, |sample| sample());
        f(&mut state, steps)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn budget(ceiling: usize, steps: usize) -> Arc<HostBudget> {
        let budget = Arc::new(HostBudget::new(ceiling));
        budget.register_steps(Arc::new(move || steps));
        budget
    }

    fn role(budget: &HostBudget, root: &str, name: &'static str) -> Result<(), RoleRefusal> {
        budget.admit_role(PathBuf::from(root), name, usize::MAX)
    }

    #[test]
    fn a_step_and_a_role_racing_for_the_last_slot_admit_one() {
        // A 2-slot budget with one step running leaves one slot.
        let budget = budget(2, 1);
        // The role takes it first: a step spawn is then refused.
        role(&budget, "/w/a", "judge").unwrap();
        assert!(budget.reserve_step().is_none());
        budget.release_role(&(PathBuf::from("/w/a"), "judge"));
        // The step takes it first: the role is refused with the combined count.
        let held = budget.reserve_step().unwrap();
        assert_eq!(
            role(&budget, "/w/b", "judge"),
            Err(RoleRefusal::Ceiling {
                active: 2,
                ceiling: 2
            })
        );
        // The spawn's claim failed: its slot is free again.
        drop(held);
        role(&budget, "/w/b", "judge").unwrap();
        assert_eq!(budget.occupancy(), 2);
    }

    #[test]
    fn a_finished_run_frees_its_slot_and_an_adopted_step_counts() {
        let budget = budget(1, 0);
        role(&budget, "/w/a", "guide").unwrap();
        assert!(budget.is_full());
        budget.release_role(&(PathBuf::from("/w/a"), "guide"));
        assert!(!budget.is_full());
        // A run the registry adopted before any tick counts at once.
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&live);
        let budget = Arc::new(HostBudget::new(1));
        budget.register_steps(Arc::new(move || counter.load(std::sync::atomic::Ordering::SeqCst)));
        live.store(1, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            role(&budget, "/w/a", "guide"),
            Err(RoleRefusal::Ceiling {
                active: 1,
                ceiling: 1
            })
        ));
    }

    #[test]
    fn a_lower_ceiling_holds_new_admissions_and_leaves_runs_alone() {
        let budget = budget(3, 0);
        role(&budget, "/w/a", "guide").unwrap();
        role(&budget, "/w/b", "judge").unwrap();
        budget.set_ceiling(1);
        assert!(matches!(role(&budget, "/w/c", "guide"), Err(RoleRefusal::Ceiling { .. })));
        assert_eq!(budget.role_count(), 2, "the running roles keep their slots");
        budget.release_role(&(PathBuf::from("/w/b"), "judge"));
        assert!(role(&budget, "/w/c", "guide").is_err(), "still over the cap");
        budget.release_role(&(PathBuf::from("/w/a"), "guide"));
        role(&budget, "/w/c", "guide").unwrap();
    }

    #[test]
    fn the_per_role_budget_counts_only_its_role() {
        let budget = budget(4, 0);
        budget
            .admit_role(PathBuf::from("/w/a"), "judge", 1)
            .unwrap();
        assert_eq!(
            budget.admit_role(PathBuf::from("/w/b"), "judge", 1),
            Err(RoleRefusal::RoleBudget {
                active: 1,
                budget: 1
            })
        );
        budget
            .admit_role(PathBuf::from("/w/b"), "doctor", 1)
            .unwrap();
        assert_eq!(
            budget.admit_role(PathBuf::from("/w/a"), "judge", 1),
            Err(RoleRefusal::InProgress)
        );
        assert_eq!(budget.role_counts().get("judge"), Some(&1));
        assert_eq!(budget.role_counts().get("doctor"), Some(&1));
    }

    #[test]
    fn an_unbounded_resumed_run_counts() {
        let budget = budget(1, 0);
        assert!(budget.take_role_unbounded(PathBuf::from("/w/a"), "guide"));
        assert!(
            !budget.take_role_unbounded(PathBuf::from("/w/a"), "guide"),
            "one per (root, role)"
        );
        assert!(budget.reserve_step().is_none(), "the resumed run holds the slot");
    }

    #[test]
    fn the_budget_line_logs_once_and_then_per_change() {
        let budget = HostBudget::new(3);
        let lines = crate::test_log_capture::capture_logs(|| {
            budget.set_ceiling(3);
            budget.set_ceiling(3);
            budget.set_ceiling(5);
            budget.set_ceiling(5);
            budget.set_ceiling(3);
        });
        let announced: Vec<&str> = lines
            .iter()
            .filter(|(level, _)| *level == log::Level::Info)
            .map(|(_, message)| message.as_str())
            .collect();
        assert_eq!(
            announced,
            vec![
                "host_budget: one host budget = 3",
                "host_budget: one host budget = 5",
                "host_budget: one host budget = 3"
            ]
        );
    }

    #[test]
    #[serial_test::serial(work_finder_max_concurrent_env)]
    fn publish_uses_the_work_finder_precedence_from_the_primary_workspace() {
        let env = crate::work_finder::WORK_FINDER_MAX_CONCURRENT_ENV;
        let prev = std::env::var(env).ok();
        std::env::remove_var(env);
        let root = tempfile::tempdir().unwrap();
        let budget = HostBudget::fallback();
        // Nothing set: the compiled fallback of 3.
        assert_eq!(budget.publish(root.path()), 3);
        let write = |body: &str| {
            std::fs::create_dir_all(root.path().join(".loom")).unwrap();
            std::fs::write(root.path().join(".loom/config.json"), body).unwrap();
        };
        write(r#"{"autonomous":{"workFinder":{"maxConcurrent":4}}}"#);
        assert_eq!(budget.publish(root.path()), 4, "a config edit is live");
        // A zero value is not a ceiling: the fallback stands.
        write(r#"{"autonomous":{"workFinder":{"maxConcurrent":0}}}"#);
        assert_eq!(budget.publish(root.path()), 3);
        std::env::set_var(env, "2");
        write(r#"{"autonomous":{"workFinder":{"maxConcurrent":9}}}"#);
        assert_eq!(budget.publish(root.path()), 2, "the env tier wins over the edit");
        write(r#"{"autonomous":{"workFinder":{"maxConcurrent":4}}}"#);
        assert_eq!(budget.publish(root.path()), 2, "a config edit under env changes nothing");
        match prev {
            Some(v) => std::env::set_var(env, v),
            None => std::env::remove_var(env),
        }
    }
}
