//! What the captain tells its crew about the burst (#17558): the state that
//! rides each of its fleet-dispatch answers, read fresh from the ledger and
//! the store's cached definition.
//!
//! The interval is the captain's runtime state
//! ([`super::Ledger`](crate::fleet_burst::Ledger)); the overlay is the
//! store's (`fleet.json` `burst.overlay`,
//! [`crate::fleet_store::burst`]). Neither is cached here: a heartbeat reads
//! a short history file, and the definition only while an interval is running
//! — a store with no burst running costs one small read. A definition that
//! cannot be read publishes nothing, so a crew daemon falls back to its
//! baseline configuration rather than to a guessed overlay; the cause is
//! logged once until it changes.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::Ledger;
use crate::fleet_dispatch::proto::BurstState;
use crate::fleet_store::burst::Definition;
use crate::fleet_store::fetch;
use crate::fleet_store::{self as store, compiled, StoreLocation};

/// Reads the captain's burst state for its fleet-dispatch answers.
pub struct Publisher {
    ledger: Ledger,
    cache_dir: PathBuf,
    location: StoreLocation,
    /// The last cause reported, so a store that stays unreadable is logged
    /// once per cause rather than once per answer.
    warned: Mutex<Option<String>>,
}

impl Publisher {
    /// A publisher over `ledger`, reading the definition from `cache_dir`.
    #[must_use]
    pub fn new(ledger: Ledger, cache_dir: PathBuf, location: StoreLocation) -> Self {
        Self {
            ledger,
            cache_dir,
            location,
            warned: Mutex::new(None),
        }
    }

    /// The publisher for the workspace whose effective config is `effective`:
    /// `fleet.repo` names the fleet, whose ledger lives under `loom_dir` and
    /// whose definition is in the snapshot cache. `Ok(None)` when the
    /// workspace configures no fleet store, so there is no fleet to publish.
    ///
    /// # Errors
    /// `fleet.repo` is not a plain `OWNER/REPO`, or the snapshot cache has no
    /// home directory to live in.
    pub fn for_workspace(
        effective: &Value,
        loom_dir: &Path,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>> {
        let Some(location) = store::resolve_location(effective, env)? else {
            return Ok(None);
        };
        let ledger_dir = super::ledger_dir(loom_dir, &location)?;
        Ok(Some(Self::new(
            Ledger::new(ledger_dir),
            store::default_cache_dir(&location)?,
            location,
        )))
    }

    /// The burst to publish at `now`: the running interval with the store's
    /// overlay. `None` with none running, and when the ledger or the
    /// definition cannot be read: nothing is laid over a fleet whose overlay
    /// is unknown.
    #[must_use]
    pub fn current(&self, now: DateTime<Utc>) -> Option<BurstState> {
        let observed = match self.ledger.status(now) {
            Ok(observed) => observed,
            Err(e) => {
                self.warn(format!("cannot read the burst history: {e}"));
                return None;
            }
        };
        // This read can be the first observer of expiry, before the scheduler sweeps.
        super::telemetry::emit(&observed.recorded);
        let interval = observed.status.interval?;
        match self.definition() {
            Ok(Some(definition)) => Some(BurstState {
                interval: interval.id,
                until: interval.until,
                overlay: definition.overlay,
            }),
            Ok(None) => {
                self.warn(format!(
                    "burst {} is running but the fleet store defines none",
                    interval.id
                ));
                None
            }
            Err(e) => {
                self.warn(format!(
                    "burst {} is running but its definition cannot be read: {e:#}",
                    interval.id
                ));
                None
            }
        }
    }

    /// The definition in the cached store snapshot, without contacting the
    /// forge: the daemon's fleet sync keeps the cache current, and an answer
    /// must not wait on a fetch.
    fn definition(&self) -> Result<Option<Definition>> {
        let Some(snapshot) = fetch::read_cache(&self.cache_dir, &self.location)? else {
            return Ok(None);
        };
        match compiled::from_snapshot(&snapshot)? {
            Some(doc) => crate::fleet_store::burst::from_compiled(&doc),
            None => Ok(None),
        }
    }

    fn warn(&self, cause: String) {
        let mut warned = self
            .warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if warned.as_deref() == Some(cause.as_str()) {
            return;
        }
        *warned = Some(cause.clone());
        log::warn!("fleet_burst: {cause}; the captain's answers carry no burst until it clears");
    }
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
