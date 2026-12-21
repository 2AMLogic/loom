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
//! start and on each roster reload ([`Scheduler::reload`]). A store that
//! cannot be read keeps the last good definition, as the roster does; one
//! that defines no schedule, or a malformed one, schedules nothing (and the
//! reason is logged, once per change).
//!
//! The gate's evidence is the captain's own token pool
//! ([`crate::tokens_pool::ranking_weekly::observe_pool`]), read only when an
//! occurrence with a gate is due. A scheduler built without a pool has no
//! evidence: a gated occurrence is skipped, never started blind.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};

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
        let read = || -> anyhow::Result<fetch::Loaded> {
            let location = store::require_location(&self.root)?;
            let cache = store::default_cache_dir(&location)?;
            let transport = GhTransport::new(&self.root, &location.repo);
            let now = chrono::Utc::now();
            let loaded =
                fetch::load(&transport, &cache, &location, fetch::Policy::AllowStale, now)?;
            if let Some(warning) = loaded.staleness_warning(now) {
                log::warn!("fleet-dispatch: {warning}");
            }
            Ok(loaded)
        };
        match read() {
            Ok(loaded) => super::defined_in(&loaded.snapshot),
            Err(e) => Defined::Unreadable(format!("cannot read the fleet store: {e:#}")),
        }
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
    /// What was last logged about the definition, so a broken store is
    /// logged once per change and not once per reload.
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
    /// each roster reload. A store that cannot be read keeps the last good
    /// definition.
    pub fn reload(&self) {
        let loaded = self.source.load();
        let mut current = self
            .definition
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // The forge that cannot be reached is no reason to forget the
        // calendar: the roster keeps its last good read the same way.
        match &loaded {
            Defined::Unreadable(why) if matches!(current.as_ref(), Some(Defined::Yes(_))) => {
                log::warn!(
                    "fleet-dispatch: the burst definition could not be re-read ({why}); keeping \
                     the last good one"
                );
                return;
            }
            _ => {}
        }
        self.announce(&loaded);
        *current = Some(loaded);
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
