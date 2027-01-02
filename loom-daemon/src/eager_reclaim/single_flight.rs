//! One reclaim pass at a time (#18036).
//!
//! The eager pass and the scheduled reaper call the same sub-passes. A pass
//! requested on entering the disk admission hold must not start beside one
//! that is already running, so both take this guard: the eager pass without
//! waiting (it skips and asks again next tick), the reaper by waiting.

use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

/// The skip reason of a pass that found another one running.
pub(super) const PASS_RUNNING: &str = "a reclaim pass is already running";

static PASS: Mutex<()> = Mutex::new(());

/// The guard, or `None` while another pass holds it.
pub(super) fn try_reclaim_pass() -> Option<MutexGuard<'static, ()>> {
    match PASS.try_lock() {
        Ok(guard) => Some(guard),
        // A pass that panicked leaves no state behind to protect.
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The guard, waiting for a running pass to finish. Blocking.
pub(crate) fn lock_reclaim_pass() -> MutexGuard<'static, ()> {
    PASS.lock().unwrap_or_else(PoisonError::into_inner)
}
