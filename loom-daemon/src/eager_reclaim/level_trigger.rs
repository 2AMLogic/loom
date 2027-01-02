//! The eager pass's trigger: the free-disk floor (#11192, re-keyed by
//! #12406).
//!
//! While the disk admission hold ([`crate::disk_floor`], #18036) is engaged a
//! pass is due on every tick as well, and entering the hold asks for one that
//! skips the pass cooldown.
//!
//! The pass used to fire when "the disk term binds the dispatch cap down",
//! plus level conditions on top. #12406 removed the disk term from the cap,
//! so the trigger is now the floor alone: while free space on the worktree
//! volume is below `diskWarnFreeGb` a pass is due on every tick. With one
//! condition left there is no trigger state to carry between ticks, so this
//! is two free functions rather than a type (#13837).
//!
//! The trigger only decides that a pass is *due*. The pass itself
//! ([`super::run_pass`]) still enforces its own cooldown, and every
//! sub-pass its own, so a level that stays true costs one cheap skipped
//! `run_for` per tick between passes, never a forge round trip.

use std::path::Path;

/// One dispatch tick's inputs to [`pass_due`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickReading {
    /// Free GB on the worktree-root volume, `None` when unmeasurable.
    pub free_gb: Option<u64>,
    /// The reaper's resolved `diskWarnFreeGb`.
    pub floor_gb: u64,
}

/// Whether this tick should ask for a pass: free space is below the floor
/// (#11192). Pure. An unmeasurable disk never fires.
#[must_use]
pub fn pass_due(r: &TickReading) -> bool {
    r.free_gb.is_some_and(|free| free < r.floor_gb)
}

/// One dispatch tick, production wiring: judge the disk admission floor,
/// probe the worktree volume, and run a pass on the blocking pool if one is
/// due. Returns the pass report when one was asked for.
pub async fn tick(root: &Path) -> Option<super::EagerReclaimReport> {
    let held = crate::disk_floor::check(root).await;
    let hold_entry = crate::disk_floor::take_reclaim_request();
    let probe_root = root.to_path_buf();
    let reading = tokio::task::spawn_blocking(move || pressure_probe(&probe_root))
        .await
        .unwrap_or(TickReading {
            free_gb: None,
            floor_gb: 0,
        });
    if !wants_pass(held, hold_entry, &reading) {
        return None;
    }
    let pass_root = root.to_path_buf();
    let report = tokio::task::spawn_blocking(move || super::run_for_with(&pass_root, hold_entry))
        .await
        .ok();
    let ran_into_one = report
        .as_ref()
        .is_none_or(|r| r.skipped.as_deref() == Some(super::single_flight::PASS_RUNNING));
    if hold_entry && ran_into_one {
        crate::disk_floor::request_reclaim();
    }
    report
}

/// Whether [`tick`] runs a pass. A taken hold-entry request always does: the
/// hold can engage (a role loop noticing) after this tick read `held`, and
/// returning then would drop the request.
pub(super) fn wants_pass(held: bool, hold_entry: bool, reading: &TickReading) -> bool {
    held || hold_entry || pass_due(reading)
}

/// Free GB on `root`'s worktree volume and the floor. Blocking (`df`, config
/// reads).
fn pressure_probe(root: &Path) -> TickReading {
    let reaper_config = crate::worktree_reaper::read_worktree_reaper_config(root);
    TickReading {
        free_gb: crate::disk_headroom::worktree_root_free_gb(root),
        floor_gb: crate::worktree_reaper::resolve_disk_warn_free_gb(&reaper_config),
    }
}
