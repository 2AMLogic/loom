//! The captain's burst scheduler (#17559): the store's calendar, run on the
//! captain's own clock.
//!
//! [`fleet_store::burst::Definition::schedule`] says **when** bursts should
//! run (a weekly calendar, a length, an optional utilisation gate). The
//! captain's dispatch server owns **whether one is running**
//! ([`super::Ledger`]), so it is the captain that runs the calendar too:
//! [`Scheduler::tick`] is called on every maintenance sweep of
//! `loom-daemon fleet-dispatch serve` (#12449). No crew host keeps a timer,
//! and no occurrence needs a store change to start.
//!
//! In order, a tick:
//!
//! 1. does nothing unless this host is the declared `fleet.captain`
//!    ([`CaptainGate`]): another host, or a fleet with no declared captain,
//!    never starts a scheduled interval, whatever else it was built with;
//! 2. writes down any passed deadline ([`Ledger::status`]), so a scheduled
//!    interval expires with no operator command;
//! 3. with a definition that carries a schedule, decides every occurrence
//!    that has fallen due ([`super::due`], [`Ledger::schedule`]) — each once,
//!    by its identity in the history.
//!
//! The definition is read from the store through [`DefinitionSource`] at
//! start and on every roster reload ([`Scheduler::reload`]), and each read
//! replaces the last (fail closed): a store that
//! no longer defines a schedule, defines a malformed one, or cannot be read
//! at all schedules nothing from that reload on, and the reason is logged
//! when it changes (an unreadable store's reason names the cache's age, so
//! it is logged at every reload during an outage). The store reader itself
//! serves its cached snapshot while the forge is unreachable, but only one
//! confirmed current within [`CACHED_DEFINITION_MAX_AGE`]; an older cache,
//! or one confirmed in the future (the clock stepped back), is unreadable. None of this
//! touches an interval already running: it still ends at its own deadline,
//! and `burst off` does not read the definition.
//!
//! The gate's evidence is the captain's own token pool
//! ([`crate::tokens_pool::ranking_weekly::observe_pool`]), read only when an
//! occurrence with a gate is due. A scheduler built without a pool has no
//! evidence: a gated occurrence is skipped, never started blind.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Duration, Utc};

use super::{due, weigh, Defined, Ledger, Record};
use crate::fleet_captain::CaptainGate;
use crate::fleet_store::burst::Gate;
use crate::tokens_pool::ranking_weekly::observe_pool;

/// Where the scheduler gets the burst definition.
pub trait DefinitionSource: Send + Sync + 'static {
    /// Read the current definition. Blocking (the store reads the forge).
    fn load(&self) -> Defined;
}

/// A fixed definition (tests).
#[derive(Debug, Clone)]
pub struct StaticDefinition(pub Defined);

impl DefinitionSource for StaticDefinition {
    fn load(&self) -> Defined {
        self.0.clone()
    }
}

/// How long the captain keeps scheduling from its cached store snapshot
/// while the forge cannot confirm it: one hour since the forge last
/// confirmed it current (twelve default reloads). Past that the definition
/// is unreadable, and no scheduled burst starts until the forge answers.
pub const CACHED_DEFINITION_MAX_AGE: Duration = Duration::hours(1);

/// What one store read says about the burst definition at `now`: a read
/// that failed, or a cached snapshot the forge last confirmed more than
/// [`CACHED_DEFINITION_MAX_AGE`] ago or after `now` (a clock stepped back,
/// so its age is unknown), is [`Defined::Unreadable`].
pub(crate) fn defined_from_read(
    read: anyhow::Result<crate::fleet_store::fetch::Loaded>,
    now: DateTime<Utc>,
) -> Defined {
    use crate::fleet_store::fetch::Freshness;
    let loaded = match read {
        Ok(loaded) => loaded,
        Err(e) => return Defined::Unreadable(format!("cannot read the fleet store: {e:#}")),
    };
    if matches!(loaded.freshness, Freshness::Cached { .. }) {
        let age = now - loaded.snapshot.manifest.confirmed_at;
        if age < Duration::zero() {
            return Defined::Unreadable(format!(
                "the forge did not answer, and the cached fleet store snapshot claims a \
                 confirmation {} in the future, so its age is unknown",
                super::plain_length(-age)
            ));
        }
        if age > CACHED_DEFINITION_MAX_AGE {
            return Defined::Unreadable(format!(
                "the forge did not answer, and the cached fleet store snapshot was last \
                 confirmed current {} ago (the scheduler trusts a cache for {})",
                super::plain_length(age),
                super::plain_length(CACHED_DEFINITION_MAX_AGE)
            ));
        }
    }
    super::defined_in(&loaded.snapshot)
}

/// The fleet store at the workspace `root` (`fleet.repo` / `LOOM_FLEET_REPO`),
/// read through the production fetch, falling back to the last good cache.
#[derive(Debug, Clone)]
pub struct FleetStoreDefinition {
    root: PathBuf,
}

impl FleetStoreDefinition {
    /// The store configured for the workspace at `root`.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }
}

impl DefinitionSource for FleetStoreDefinition {
    fn load(&self) -> Defined {
        use crate::fleet_store::{self as store, fetch, gh::GhTransport};
        let now = chrono::Utc::now();
        let read = || -> anyhow::Result<fetch::Loaded> {
            let location = store::require_location(&self.root)?;
            let cache = store::default_cache_dir(&location)?;
            let transport = GhTransport::new(&self.root, &location.repo);
            let loaded =
                fetch::load(&transport, &cache, &location, fetch::Policy::AllowStale, now)?;
            if let Some(warning) = loaded.staleness_warning(now) {
                log::warn!("fleet-dispatch: {warning}");
            }
            Ok(loaded)
        };
        defined_from_read(read(), now)
    }
}

/// The captain's burst scheduler for one fleet.
pub struct Scheduler {
    gate: CaptainGate,
    ledger: Ledger,
    source: Arc<dyn DefinitionSource>,
    /// The definition as last read; `None` until the first read.
    definition: Mutex<Option<Defined>>,
    /// The captain's own token pool, the gate's evidence. `None`: no
    /// evidence, so a gated occurrence is never started.
    tokens_dir: Option<PathBuf>,
    /// What was last logged about the definition, so an unchanged state is
    /// not logged again on every reload.
    logged: Mutex<Option<String>>,
}

impl Scheduler {
    /// A scheduler for the fleet whose ledger is `ledger`, running only on
    /// the host the `gate` names as captain.
    #[must_use]
    pub fn new(
        gate: CaptainGate,
        ledger: Ledger,
        source: Arc<dyn DefinitionSource>,
        tokens_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            gate,
            ledger,
            source,
            definition: Mutex::new(None),
            tokens_dir,
            logged: Mutex::new(None),
        }
    }

    /// Read the definition from the store. Blocking; called at start and on
    /// every roster reload. The read replaces the last one whatever it says
    /// (fail closed): a removed, malformed or unreadable definition schedules
    /// nothing until a later reload reads a usable one. The store reader
    /// already bridges a short forge outage with its cache
    /// ([`CACHED_DEFINITION_MAX_AGE`]).
    pub fn reload(&self) {
        let loaded = self.source.load();
        self.announce(&loaded);
        *self
            .definition
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(loaded);
    }

    /// The definition as last read; `None` before the first read.
    #[must_use]
    pub fn definition(&self) -> Option<Defined> {
        self.definition
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Evaluate the calendar at `now`. Returns the records the tick
    /// appended, in order: any expiry it wrote down, then one per occurrence
    /// it decided. Each is a `loom.burst` span
    /// ([`super::telemetry::emit`]).
    pub fn tick(&self, now: DateTime<Utc>) -> Vec<Record> {
        if !self.gate.is_armed() {
            return Vec::new();
        }
        let mut recorded = Vec::new();
        // Whoever started it, an interval past its deadline ends now.
        match self.ledger.status(now) {
            Ok(observed) => recorded.extend(observed.recorded),
            Err(e) => log::warn!("fleet-dispatch: the burst ledger could not be read: {e}"),
        }
        let scheduled = self
            .definition
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|d| match d {
                Defined::Yes(definition) => definition
                    .schedule
                    .clone()
                    .map(|schedule| (definition.max_length, schedule)),
                _ => None,
            });
        let Some((max_length, schedule)) = scheduled else {
            return recorded;
        };
        for occurrence in due(&schedule, now) {
            let tokens_dir = self.tokens_dir.clone();
            let observe = move |gate: &Gate| {
                weigh(gate, tokens_dir.as_deref().and_then(observe_pool).as_ref(), now)
            };
            let decided = self.ledger.schedule(max_length, &occurrence, &observe, now);
            match decided {
                Ok(Some(decision)) => {
                    if let Some(last) = decision.recorded.last() {
                        log::info!(
                            "fleet-dispatch: burst {} for scheduled occurrence {}: {}",
                            last.event.as_str(),
                            occurrence.id(),
                            last.reason
                        );
                    }
                    recorded.extend(decision.recorded);
                }
                // Already decided, by this process or an earlier one.
                Ok(None) => {}
                Err(e) => log::warn!(
                    "fleet-dispatch: scheduled burst occurrence {} could not be decided: {e}",
                    occurrence.id()
                ),
            }
        }
        recorded
    }

    /// Say what the store defines, once per distinct state.
    fn announce(&self, defined: &Defined) {
        let message = match defined {
            Defined::Yes(definition) => match &definition.schedule {
                Some(schedule) => {
                    let entries: Vec<String> =
                        schedule.weekly.iter().map(|w| w.describe()).collect();
                    format!(
                        "burst schedule loaded: every {} UTC, {} long{}",
                        entries.join(", "),
                        super::plain_length(schedule.length),
                        if schedule.gate.is_some() {
                            ", behind the utilisation gate"
                        } else {
                            ""
                        }
                    )
                }
                None => {
                    "the fleet store defines a manual-only burst: nothing is scheduled".to_string()
                }
            },
            Defined::No => "the fleet store defines no burst: nothing is scheduled".to_string(),
            Defined::Invalid(why) => {
                format!("the fleet store's burst definition is not usable, so no scheduled burst can start: {why}")
            }
            Defined::Unreadable(why) => {
                format!("the burst definition could not be read from the fleet store, so no scheduled burst can start: {why}")
            }
        };
        let mut logged = self.logged.lock().unwrap_or_else(PoisonError::into_inner);
        if logged.as_deref() == Some(message.as_str()) {
            return;
        }
        if matches!(defined, Defined::Invalid(_) | Defined::Unreadable(_)) {
            log::warn!("fleet-dispatch: {message}");
        } else {
            log::info!("fleet-dispatch: {message}");
        }
        *logged = Some(message);
    }
}

#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;
