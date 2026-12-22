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
//! - an answer carrying a burst ([`apply_answer`]) puts that overlay in force;
//! - an answer carrying none (no burst running, or a captain from before
//!   #17558) ends it;
//! - one of those calls getting no answer ([`contact_failed_at`]) sets it aside
//!   at once, so a missed response never keeps the stronger model mix active.
//!   Only the calls whose answers carry the state decide it: the heartbeat,
//!   the work request and the claim. A notification that failed (`release`,
//!   `refuse`, the filing lock) says nothing about the burst and leaves it.
//! - the worker's own clock ends it: at `now >= until` the overlay is over
//!   whether or not another answer comes ([`current_for`] lapses it on read,
//!   and a timer [`apply_answer`] arms does so on the instant).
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
//! Every change bumps a generation ([`generation`]) for subscribers,
//! and is published on [`subscribe`]: the role loops re-resolve their interval
//! when it changes, so a burst's cadence begins and ends with the burst in the
//! same daemon process.
//!
//! # Reported, not only applied (#17560)
//!
//! What the crew applies is also what an operator comparing runs needs:
//! [`view_for`] is the overlay in force for a workspace as a
//! [`BurstView`], for the daemon's status and each dispatch tick, and
//! [`ACTIVE_ATTRIBUTE`] on a launch's `loom.runtime.run` span says whether
//! the overlay was in that launch's configuration
//! ([`crate::config_resolver::resolve_launch_config`]) — a run held open
//! across an edge keeps the value its own launch resolved.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::config_resolver::resolve_without_burst;
use crate::fleet_dispatch::worker::{endpoint, endpoint_in};
use crate::fleet_store::burst::{validate_overlay, MAX_BURST_LENGTH};
use crate::fleet_store::{resolve_location, StoreLocation};
use crate::types::BurstView;

/// Span attribute saying whether the burst overlay was in force for a launch
/// (#17560): `"true"` or `"false"` on that launch's `loom.runtime.run` span,
/// stamped from the configuration the launch resolved. Admitted by the span
/// sanitizer (`telemetry::trace::span::bounded_attributes`) and the gateway
/// collector's span `keep_keys`.
pub const ACTIVE_ATTRIBUTE: &str = "loom.burst.active";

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
#[derive(PartialEq)]
struct Active {
    state: Arc<BurstState>,
    dispatch_root: PathBuf,
    captain: String,
}

static ACTIVE: RwLock<Option<Arc<Active>>> = RwLock::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static TEST_ROOT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
#[cfg(test)]
static PINNED_NOW: std::sync::Mutex<Option<DateTime<Utc>>> = std::sync::Mutex::new(None);

fn read() -> std::sync::RwLockReadGuard<'static, Option<Arc<Active>>> {
    ACTIVE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write() -> std::sync::RwLockWriteGuard<'static, Option<Arc<Active>>> {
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

/// Isolate parallel fixtures (including their managed workspaces) from this
/// process-wide state. Fleet membership itself is checked in `current_for`.
fn in_test_scope(root: &Path) -> bool {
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
            .is_some_and(|scope| root.starts_with(scope))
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
/// Cadence subscribers follow these transitions.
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
    if !in_test_scope(root) {
        return None;
    }
    let active = read().clone()?;
    if now() >= active.state.until {
        end_if_current(&active, "reached its deadline");
        return None;
    }
    let host_config = resolve_without_burst(&active.dispatch_root);
    if endpoint_in(&host_config).as_deref() != Some(&active.captain) {
        end_if_current(&active, "lost its configured dispatch endpoint");
        return None;
    }
    if !within(root, &active.dispatch_root) {
        let member = roster_member(&active.dispatch_root, root);
        // Only a roster member's own declaration is read: an unmanaged
        // workspace is refused before its config is touched.
        if !member
            || !burst_covers(
                member,
                &declared_fleet(&host_config),
                &declared_fleet(&resolve_without_burst(root)),
            )
        {
            return None;
        }
    }
    Some(Arc::clone(&active.state))
}

/// The burst in force for the workspace at `root`, as the daemon reports it
/// (#17560): the interval's id and the absolute deadline this host applies,
/// through the production scope and deadline check of [`current_for`], or
/// the baseline. An uncovered workspace reads as baseline on an active host.
#[must_use]
pub fn view_for(root: &Path) -> BurstView {
    current_for(root).map_or_else(BurstView::default, |state| BurstView {
        active: true,
        interval: Some(state.interval.clone()),
        until: Some(state.until),
    })
}

/// The fleet store a workspace's own config tiers declare (`fleet.repo` /
/// `fleet.ref`), from those tiers alone (#17558).
///
/// The process environment is deliberately not consulted: `LOOM_FLEET_REPO`
/// is exported to the daemon's supervisor (and so to everything it spawns) on
/// fleet hosts, and it would stamp one store onto every workspace on the host.
/// The resolution is the baseline one ([`resolve_without_burst`]), validated
/// against every tier file's stamp, so an edit to a tier is seen on the next
/// read.
fn declared_fleet(config: &Value) -> anyhow::Result<Option<StoreLocation>> {
    resolve_location(config, &|_| None)
}

/// Whether a burst the captain confirmed for the daemon's dispatch root also
/// covers another workspace on the same host (#17558). Pure: decided from
/// roster membership ([`roster_member`]) and the two declared fleet
/// identities ([`declared_fleet`]), so it answers the same on CI, on a fleet
/// worker and on a workstation.
///
/// - Not a member of the dispatch root's cached fleet roster: not covered,
///   whatever it declares. Routing its claims to this host's captain is
///   coordination, not membership of the fleet that defined the burst.
/// - A member that declares no store: covered (the roster is the proof).
/// - A member that declares a store: covered only when the dispatch root
///   declares the same valid `OWNER/REPO` at the same ref. Its own config
///   saying it reads another store, or an unusable declaration, keeps it at
///   baseline.
#[must_use]
pub(crate) fn burst_covers(
    member: bool,
    host: &anyhow::Result<Option<StoreLocation>>,
    workspace: &anyhow::Result<Option<StoreLocation>>,
) -> bool {
    member
        && match workspace {
            Err(_) => false,
            Ok(None) => true,
            Ok(Some(own)) => matches!(host, Ok(Some(host)) if host == own),
        }
}

/// The workspaces the dispatch root's fleet store roster manages on this host,
/// as the last roster pass that read it computed them
/// ([`crate::fleet_store::roster::Roster::desired`], normalized the way roster
/// sync compares registered workspaces), recorded by
/// [`crate::fleet_sync`] for the workspace it syncs.
#[derive(PartialEq)]
struct Membership {
    workspace: PathBuf,
    roots: Vec<PathBuf>,
}

static MEMBERSHIP: RwLock<Option<Arc<Membership>>> = RwLock::new(None);

/// Record (`Some`) or forget (`None`) the managed workspace set that a fleet
/// sync roster pass of `workspace` computed (#17558). In memory only: a
/// restarted daemon covers only its dispatch root until its first roster pass.
pub(crate) fn record_roster(workspace: &Path, managed: Option<Vec<PathBuf>>) {
    if !in_test_scope(workspace) {
        return;
    }
    let next = managed.map(|roots| {
        Arc::new(Membership {
            workspace: workspace.to_path_buf(),
            roots,
        })
    });
    {
        let mut slot = MEMBERSHIP
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *slot == next {
            return;
        }
        *slot = next;
    }
    // Coverage moved for some workspaces: role loops re-read their cadence.
    changed();
}

/// Whether `root` is the workspace at `workspace` or one of its issue
/// worktrees (`<workspace>/.loom/worktrees/...`). Anchored on the known
/// workspace, never derived from `root` alone, so a workspace that itself
/// sits under some other checkout's worktree directory is not taken for that
/// checkout.
fn within(root: &Path, workspace: &Path) -> bool {
    root == workspace || root.starts_with(workspace.join(".loom").join("worktrees"))
}

/// Whether `root` belongs to a workspace the cached roster of
/// `dispatch_root`'s fleet store manages ([`within`]). No roster recorded, or
/// one recorded for another workspace: `false`. Compared as given first, then
/// canonicalized as the roster's paths were, so a hit costs no system call.
fn roster_member(dispatch_root: &Path, root: &Path) -> bool {
    let Some(membership) = MEMBERSHIP
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    else {
        return false;
    };
    if membership.workspace != dispatch_root {
        return false;
    }
    let listed = |path: &Path| membership.roots.iter().any(|managed| within(path, managed));
    listed(root) || std::fs::canonicalize(root).is_ok_and(|path| listed(&path))
}

/// Discard a burst when the configured dispatch endpoint changes, even when
/// the worker sees the change before its next config read.
pub(crate) fn observe_endpoint(dispatch_root: &Path, url: Option<&str>) {
    let observed = read().clone();
    if let Some(active) = observed {
        if active.dispatch_root == dispatch_root && Some(active.captain.as_str()) != url {
            end_if_current(&active, "lost its configured dispatch endpoint");
        }
    }
}

/// Accept a reply only from the currently configured captain. An absent or
/// invalid burst on that channel returns the crew to its baseline.
pub(crate) fn apply_answer(dispatch_root: &Path, captain: &str, state: Option<BurstState>) -> bool {
    if !in_test_scope(dispatch_root) {
        return false;
    }
    let configured = endpoint(dispatch_root);
    if configured.as_deref() != Some(captain) {
        observe_endpoint(dispatch_root, configured.as_deref());
        return false;
    }
    let next = state
        .filter(|state| {
            let remaining = state.until - now();
            if remaining <= chrono::Duration::zero() {
                return false;
            }
            if remaining > MAX_BURST_LENGTH {
                log::warn!("fleet_burst: rejected captain deadline more than 24 hours ahead");
                return false;
            }
            if let Err(e) = validate_overlay(&state.overlay) {
                log::warn!("fleet_burst: rejected captain overlay: {e:#}");
                return false;
            }
            true
        })
        .map(|state| {
            Arc::new(Active {
                state: Arc::new(state),
                dispatch_root: dispatch_root.to_path_buf(),
                captain: captain.to_owned(),
            })
        });
    {
        let mut active = write();
        if *active == next {
            return false;
        }
        active.clone_from(&next);
    }
    changed();
    if let Some(active) = next {
        log::info!(
            "fleet_burst: captain's burst {} is in force until {}",
            active.state.interval,
            active.state.until
        );
        arm_deadline(active);
    } else {
        log::info!(
            "fleet_burst: the captain's burst ended; new work uses the baseline configuration"
        );
    }
    true
}

/// A failed contact invalidates only the burst confirmed by that endpoint.
pub(crate) fn contact_failed_at(dispatch_root: &Path, captain: &str) -> bool {
    let observed = read().clone();
    observed.is_some_and(|active| {
        active.dispatch_root == dispatch_root
            && active.captain == captain
            && end_if_current(&active, "lost contact with the captain")
    })
}

/// A stale timer or read must never clear a more recently confirmed burst.
fn end_if_current(observed: &Arc<Active>, reason: &str) -> bool {
    let mut active = write();
    if !active
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, observed))
    {
        return false;
    }
    *active = None;
    drop(active);
    changed();
    log::info!(
        "fleet_burst: burst {} {reason}; new work uses the baseline configuration",
        observed.state.interval
    );
    true
}

fn arm_deadline(active: Arc<Active>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let remaining = (active.state.until - now())
        .to_std()
        .unwrap_or(Duration::ZERO);
    let observed = Arc::downgrade(&active);
    runtime.spawn(async move {
        tokio::time::sleep(remaining).await;
        if let Some(active) = observed.upgrade() {
            end_if_current(&active, "reached its deadline");
        }
    });
}

#[cfg(test)]
const TEST_CAPTAIN: &str = "http://test-captain";

#[cfg(test)]
pub(crate) fn apply(root: &Path, state: Option<BurstState>) -> bool {
    apply_answer(root, TEST_CAPTAIN, state)
}

#[cfg(test)]
fn contact_failed(root: &Path) -> bool {
    contact_failed_at(root, TEST_CAPTAIN)
}

/// Clear the overlay in force for tests, as a restart does.
#[cfg(test)]
pub(crate) fn reset() {
    *write() = None;
    *MEMBERSHIP
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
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
    /// A participating host with a real dispatch config tier.
    pub(crate) fn enabled(root: &Path) -> Self {
        let scope = Self::new(root);
        let path = root.join(crate::config_resolver::PROJECT_CONFIG_REL);
        assert!(!path.exists(), "fixture already has a project tier");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            serde_json::json!({"fleetDispatch": {"enabled": true, "url": TEST_CAPTAIN}})
                .to_string(),
        )
        .unwrap();
        scope
    }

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
