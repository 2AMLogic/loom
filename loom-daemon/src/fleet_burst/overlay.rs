//! The crew side of a burst (#17558): the overlay a crew daemon applies while
//! the captain's answers say a burst is running, and nothing else.
//!
//! The captain owns whether a burst is running ([`super`], #17557). A crew
//! daemon never reads a ledger and never decides for itself. It applies what
//! the captain's last answer said, as one config tier **above the per-repo
//! fleet tier and below the host-local tier**
//! ([`crate::config_resolver::resolve_effective_config`], and the role draw's
//! [`Layer::Burst`](crate::runtime_preference::role_draw::Layer::Burst)), and
//! for new work only: a launch that already resolved its configuration keeps
//! it.
//!
//! # Fresh confirmation, always
//!
//! The state is in memory and nowhere else, so a restarted daemon begins with
//! none. It changes only through what the captain said:
//!
//! - an answer carrying a burst ([`apply`]) puts that overlay in force;
//! - an answer carrying none (no burst running, or a captain from before
//!   #17558) ends it;
//! - one of those calls getting no answer ([`contact_failed`]) sets it aside
//!   at once, so a missed response never keeps the stronger model mix active.
//!   Only the calls whose answers carry the state decide it: the heartbeat,
//!   the work request and the claim. A notification that failed (`release`,
//!   `refuse`, the filing lock) says nothing about the burst and leaves it.
//! - the worker's own clock ends it: at `now >= until` the overlay is over
//!   whether or not another answer comes ([`current_for`] lapses it on read,
//!   and a timer [`apply`] arms does so on the instant).
//!
//! A host with fleet dispatch off never hears from the captain, so it never
//! applies one. The dispatch fallback
//! ([`crate::fleet_dispatch::fallback`]) is unchanged by any of this: it
//! decides whether a claim is asked, not which configuration a launch uses.
//!
//! # Readers that see file tiers only
//!
//! The overlay is not a file. [`config_resolver::source_of`] and the other
//! provenance readers (`config get`, `resolve_key_with_source`, the
//! hold-preserving `resolve_effective_config_checked`) keep answering from the
//! tier files, which is also all a one-shot command ever sees: the overlay
//! exists only in a daemon the captain has answered.
//!
//! # The cadence follows
//!
//! Every change bumps a generation ([`generation`]) the config cache keys on,
//! and is published on [`subscribe`]: the role loops re-resolve their interval
//! when it changes, so a burst's cadence begins and ends with the burst in the
//! same daemon process.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

/// What the captain said about the burst, as it rides each of its answers
/// (#17558): which interval, until when, and the store's `burst.overlay`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BurstState {
    /// The interval's id (`<start>-<n>` in the captain's history).
    pub interval: String,
    /// The interval's absolute deadline: at this instant the overlay is over.
    pub until: DateTime<Utc>,
    /// The fleet store's `burst.overlay`: an object.
    pub overlay: Value,
}

/// The state in force, shared so a read hands out a handle, not a copy of
/// the overlay: the config resolver asks on every resolution.
static ACTIVE: RwLock<Option<Arc<BurstState>>> = RwLock::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static TEST_ROOT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
#[cfg(test)]
static PINNED_NOW: std::sync::Mutex<Option<DateTime<Utc>>> = std::sync::Mutex::new(None);

fn read() -> std::sync::RwLockReadGuard<'static, Option<Arc<BurstState>>> {
    ACTIVE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write() -> std::sync::RwLockWriteGuard<'static, Option<Arc<BurstState>>> {
    ACTIVE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The worker's wall clock.
fn now() -> DateTime<Utc> {
    #[cfg(test)]
    {
        let pinned = *PINNED_NOW
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pinned) = pinned {
            return pinned;
        }
    }
    Utc::now()
}

/// Whether the overlay in force applies to `root`. Every root of a host in
/// fleet mode; a test names the one root it is scoping the state to, so a
/// concurrent test's daemon never resolves another test's overlay.
fn applies_to(root: &Path) -> bool {
    #[cfg(not(test))]
    {
        let _ = root;
        true
    }
    #[cfg(test)]
    {
        TEST_ROOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            == Some(&root.to_path_buf())
    }
}

fn changes() -> &'static watch::Sender<u64> {
    static CHANGES: OnceLock<watch::Sender<u64>> = OnceLock::new();
    CHANGES.get_or_init(|| watch::channel(generation()).0)
}

/// Record a change: the next generation, published to every subscriber.
fn changed() -> u64 {
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = changes().send(generation);
    generation
}

/// The overlay generation: changed by every start, end, extension and lapse.
/// The config cache keys on it, so a cached resolution never outlives the
/// overlay it was resolved under.
#[must_use]
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// A receiver that sees every change of [`generation`].
#[must_use]
pub fn subscribe() -> watch::Receiver<u64> {
    changes().subscribe()
}

/// The overlay in force for the workspace at `root`, or `None`. A burst whose
/// deadline this host's clock has passed is lapsed here, on the read, so a
/// warm cache and a captain that never answers again still return to baseline
/// at `until`.
#[must_use]
pub fn current_for(root: &Path) -> Option<Arc<BurstState>> {
    if !applies_to(root) {
        return None;
    }
    let active = read().clone();
    match active {
        Some(state) if now() < state.until => Some(state),
        Some(state) => {
            lapse(state.until);
            None
        }
        None => None,
    }
}

/// Record what the captain's answer to a call for the workspace at `root`
/// said about the burst. `Some` puts that overlay in force until its
/// deadline; `None` (no burst running, or a captain from before #17558) ends
/// any overlay in force. A deadline this host's clock has already passed, or
/// an overlay that is not an object, reads as `None`. Returns whether the
/// overlay in force changed.
pub fn apply(root: &Path, state: Option<BurstState>) -> bool {
    if !applies_to(root) {
        return false;
    }
    let next = state.filter(|state| {
        if !state.overlay.is_object() {
            log::warn!(
                "fleet_burst: the captain's burst {} carried an overlay that is not an object; \
                 ignored",
                state.interval
            );
            return false;
        }
        now() < state.until
    });
    let prior = read().clone();
    if prior.as_deref() == next.as_ref() {
        return false;
    }
    *write() = next.clone().map(Arc::new);
    changed();
    match (prior.as_deref(), next.as_ref()) {
        (None, Some(state)) => log::info!(
            "fleet_burst: the captain's burst {} is in force until {}; new work uses its \
             overlay (#17558)",
            state.interval,
            state.until
        ),
        (Some(_), Some(state)) => log::info!(
            "fleet_burst: the captain's burst {} now runs until {}",
            state.interval,
            state.until
        ),
        (Some(prior), None) => log::info!(
            "fleet_burst: the captain's burst {} ended; new work uses the baseline \
             configuration",
            prior.interval
        ),
        (None, None) => {}
    }
    if let Some(state) = &next {
        arm_deadline(state.until);
    }
    true
}

/// A call to the captain for the workspace at `root` got no answer: the
/// overlay in force is set aside until an answer confirms a burst again.
/// Returns whether there was one.
pub fn contact_failed(root: &Path) -> bool {
    if !applies_to(root) {
        return false;
    }
    let Some(prior) = write().take() else {
        return false;
    };
    changed();
    log::warn!(
        "fleet_burst: the captain did not answer; burst {} is set aside until an answer \
         confirms it again, and new work uses the baseline configuration (#17558)",
        prior.interval
    );
    true
}

/// End the overlay in force when its deadline is `until` (the timer armed by
/// [`apply`], or a read that found the deadline passed). A deadline that was
/// extended since is left to the timer armed for it. Returns whether an
/// overlay ended.
fn lapse(until: DateTime<Utc>) -> bool {
    let mut active = write();
    match active.as_deref() {
        Some(state) if state.until == until => {
            let interval = state.interval.clone();
            *active = None;
            drop(active);
            changed();
            log::info!(
                "fleet_burst: the captain's burst {interval} reached its deadline; new work \
                 uses the baseline configuration"
            );
            true
        }
        _ => false,
    }
}

/// Sleep until the deadline on the runtime this is called in, then lapse. With
/// no runtime (a synchronous caller outside the daemon) the read-time lapse in
/// [`current_for`] ends it instead.
fn arm_deadline(until: DateTime<Utc>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let remaining = (until - now()).to_std().unwrap_or(Duration::ZERO);
    runtime.spawn(async move {
        tokio::time::sleep(remaining).await;
        lapse(until);
    });
}

/// Clear the overlay in force for tests, as a restart does.
#[cfg(test)]
pub(crate) fn reset() {
    *write() = None;
}

/// Pin this process's burst clock to `now` until the returned guard is
/// dropped (tests).
#[cfg(test)]
#[must_use]
pub(crate) struct ClockPin;

#[cfg(test)]
pub(crate) fn pin_now(now: DateTime<Utc>) -> ClockPin {
    *PINNED_NOW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(now);
    ClockPin
}

/// Move the pinned burst clock to `now` (tests).
#[cfg(test)]
pub(crate) fn set_now(now: DateTime<Utc>) {
    *PINNED_NOW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(now);
}

#[cfg(test)]
impl Drop for ClockPin {
    fn drop(&mut self) {
        *PINNED_NOW
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Held by every [`TestScope`], so two tests that apply an overlay never
/// share the one slot it lives in, whatever serial keys their attributes use.
#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Scope the overlay in force to the workspace at `root` for the guard's
/// lifetime, starting from none (tests). Only a call naming `root` changes
/// the state, so no other test's worker can; and the guard holds a lock that
/// serializes every test that has one.
#[cfg(test)]
pub(crate) struct TestScope {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl TestScope {
    pub(crate) fn new(root: &Path) -> Self {
        let lock = TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset();
        *TEST_ROOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root.to_path_buf());
        Self { _lock: lock }
    }
}

#[cfg(test)]
impl Drop for TestScope {
    fn drop(&mut self) {
        reset();
        *TEST_ROOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

#[cfg(test)]
#[path = "overlay_tests.rs"]
mod tests;
