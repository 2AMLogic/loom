//! The daemon's process-global [`InProgressGuard`] handle and its read-backs:
//! the live role-agent count (`loom-daemon status`, #6102), the per-role count
//! behind `loom.dispatch.busy_slots` (#11847) and the shared ceiling
//! (`HostBudget`, #17548). Split out of `role_runner.rs` so the per-role read
//! did not grow that file.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use super::InProgressGuard;

/// The daemon's single [`InProgressGuard`], registered once at startup so
/// out-of-band readers (`loom-daemon status` via [`crate::ipc`]) can sample the
/// live role-agent count without threading the `Arc` through the IPC server —
/// the same process-global read-back shape
/// `crate::admission_brake::register_global` (removed, #12406) uses for the brake.
static GLOBAL_IN_PROGRESS: OnceLock<InProgressGuard> = OnceLock::new();

/// Register the process-global [`InProgressGuard`] handle. Idempotent: only the
/// first registration wins (there is exactly one guard per daemon process).
pub fn register_global_in_progress(set: InProgressGuard) {
    let _ = GLOBAL_IN_PROGRESS.set(set);
}

/// The shared ceiling the daemon last published (#17548), or `None` when no
/// guard is registered: no role runner and no step tick in this process.
#[must_use]
pub fn global_host_ceiling() -> Option<usize> {
    GLOBAL_IN_PROGRESS.get().map(|g| g.ceiling())
}

/// Live count of role invocations in flight across every managed workspace,
/// read from the process-global guard (#6102).
///
/// `0` when no guard has been registered (role runner never spawned, or a
/// non-daemon process such as the `calibrate` CLI) — honestly "no role agents
/// observed here", the same zero-behavior-change contract
/// `crate::admission_brake::global_is_holding` (removed, #12406) has.
///
/// This is the count that [`crate::types::DaemonStatusReport::active_role_agents`]
/// reports, so `loom-daemon status` shows total agent load — sweeps *and* role
/// agents — from one place rather than making an operator run `pgrep`.
#[must_use]
pub fn global_active_run_count() -> usize {
    GLOBAL_IN_PROGRESS.get().map_or(0, |g| g.role_count())
}

/// Role invocations in flight per role across every managed workspace, or
/// `None` when no guard is registered: no role runner in this process, so
/// there is nothing measured to report (#11847).
#[must_use]
pub fn global_active_runs_by_role() -> Option<BTreeMap<&'static str, usize>> {
    GLOBAL_IN_PROGRESS.get().map(|g| g.role_counts())
}

/// The role pool as `busy_slots` reports it (#11847, #17548): each role's
/// runs in flight and the shared ceiling they were admitted under, or `None`
/// when no guard is registered.
#[must_use]
pub fn global_role_pool() -> Option<(BTreeMap<&'static str, usize>, usize)> {
    GLOBAL_IN_PROGRESS
        .get()
        .map(|g| (g.role_counts(), g.ceiling()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    #[test]
    fn runs_are_counted_per_role_across_roots() {
        let set = crate::role_runner::new_in_progress_guard();
        let root = |p: &str| PathBuf::from(p);
        let _a = crate::role_runner::RoleRunGuard::try_acquire(set.clone(), root("/w/a"), "judge");
        let _b = crate::role_runner::RoleRunGuard::try_acquire(set.clone(), root("/w/b"), "judge");
        let _c = crate::role_runner::RoleRunGuard::try_acquire(set.clone(), root("/w/a"), "doctor");
        let _d =
            crate::role_runner::RoleRunGuard::try_acquire(set.clone(), root("/w/a"), "curator");
        let counts = set.role_counts();
        assert_eq!(counts.get("judge"), Some(&2));
        assert_eq!(counts.get("doctor"), Some(&1));
        assert_eq!(counts.get("curator"), Some(&1));
        assert_eq!(counts.values().sum::<usize>(), set.role_count());
    }
}
