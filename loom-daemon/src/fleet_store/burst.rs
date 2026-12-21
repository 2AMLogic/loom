//! The fleet's burst definition, read from the compiled `fleet.json` (#17557).
//!
//! A burst is a time-boxed config overlay the fleet captain switches on at
//! runtime ([`crate::fleet_burst`]). The store says only **what a burst is**;
//! whether one is running is the captain's state, never a store commit.
//!
//! ```json
//! {"burst": {
//!    "overlay": {"autonomous": {"modelFallback": {"enabled": true}}},
//!    "default_hours": 1,
//!    "max_hours": 4
//! }}
//! ```
//!
//! - `overlay`: a config fragment (a JSON object), applied by crew daemons
//!   above the per-repo fleet tier while a burst is active (#17558). Its
//!   contents are the fleet's own choice and are not interpreted here.
//! - `default_hours`: how long `burst on` runs when `--hours` is omitted.
//! - `max_hours`: the longest one interval may be, start to deadline.
//!
//! Both lengths are JSON numbers above zero (fractions allowed), read to the
//! whole second, with `default_hours <= max_hours`. Other keys in the block
//! are left to their own readers.
//!
//! The section is optional and is validated here, by its reader, as
//! `dispatch.dispatchers` ([`super::dispatchers`]) and `loom_min_version`
//! ([`super::floor`]) are: a store without it has no definition
//! (`Ok(None)`), and a malformed one is an error that refuses every burst
//! request but never stops the roster, run-state or tier readers.

use anyhow::{anyhow, bail, Result};
use chrono::Duration;
use serde_json::Value;

use super::compiled::Compiled;

/// The top-level `fleet.json` key.
pub const KEY: &str = "burst";

/// What the store says a burst is.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    /// The config overlay crew daemons apply while a burst is active.
    pub overlay: Value,
    /// The length of an interval started without an explicit one.
    pub default_length: Duration,
    /// The longest an interval may be, from its start to its deadline.
    pub max_length: Duration,
}

/// The definition in `doc`: `Ok(None)` when the store defines no burst,
/// `Err` when it defines one this reader cannot accept.
pub fn from_compiled(doc: &Compiled) -> Result<Option<Definition>> {
    let Some(block) = doc.burst() else {
        return Ok(None);
    };
    let block = block
        .as_object()
        .ok_or_else(|| anyhow!("`{KEY}` must be an object"))?;
    let overlay = match block.get("overlay") {
        Some(overlay) if overlay.is_object() => overlay.clone(),
        Some(_) => bail!("`{KEY}.overlay` must be an object"),
        None => bail!("`{KEY}.overlay` is missing"),
    };
    let default_length = length(block.get("default_hours"), "default_hours")?;
    let max_length = length(block.get("max_hours"), "max_hours")?;
    if default_length > max_length {
        bail!("`{KEY}.default_hours` is longer than `{KEY}.max_hours`");
    }
    Ok(Some(Definition {
        overlay,
        default_length,
        max_length,
    }))
}

fn length(value: Option<&Value>, key: &str) -> Result<Duration> {
    let value = value.ok_or_else(|| anyhow!("`{KEY}.{key}` is missing"))?;
    value
        .as_f64()
        .and_then(hours)
        .ok_or_else(|| anyhow!("`{KEY}.{key}` must be a number of hours above zero, got {value}"))
}

/// `hours` as a length to the whole second. `None` unless it is finite, at
/// least one second, and small enough to add to a date.
#[must_use]
pub fn hours(hours: f64) -> Option<Duration> {
    let seconds = (hours * 3600.0).round();
    // Ten thousand years: far past any deadline, and well inside what a
    // `DateTime` can hold, so adding it never overflows.
    if !(1.0..=315_576_000_000.0).contains(&seconds) {
        return None;
    }
    // In range, and a whole number: the cast is exact.
    Duration::try_seconds(seconds as i64)
}

#[cfg(test)]
#[path = "tests/burst_tests.rs"]
mod tests;
