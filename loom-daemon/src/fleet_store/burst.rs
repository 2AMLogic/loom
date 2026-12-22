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
//!   capacity and model settings are checked before the definition can be used.
//! - `default_hours`: how long `burst on` runs when `--hours` is omitted.
//! - `max_hours`: the longest one interval may be, start to deadline.
//!
//! Both lengths are JSON numbers above zero (fractions allowed), read to the
//! whole second, with `default_hours <= max_hours`. Other keys in the block
//! are left to their own readers.
//!
//! # The schedule (#17559)
//!
//! An optional `schedule` turns bursts from an operator's switch into a
//! calendar the captain runs on its own. The operator's manual controls keep
//! precedence over it.
//!
//! ```json
//! {"burst": {
//!    "overlay": {},
//!    "default_hours": 1,
//!    "max_hours": 4,
//!    "schedule": {
//!      "weekly": ["tue 14:00", "sat 09:30"],
//!      "hours": 2,
//!      "cooldown_hours": 48,
//!      "gate": {"utilization_below": 0.6, "weekly_reset_required": true}
//!    }
//! }}
//! ```
//!
//! | Key | Contract |
//! |---|---|
//! | `weekly` | Required. One entry, or a list of them: `<day> <HH:MM>`. The day is `mon`..`sun` (a full name such as `tuesday` reads too, in any case) and the time is 24-hour. **Times are UTC**: the store is one document read by hosts in many zones, so no other zone is read. A trailing `Z` or `UTC` is accepted for explicitness; anything else is malformed. An entry listed twice is malformed |
//! | `hours` | Optional, above zero: how long each occurrence runs. `default_hours` when omitted. It may exceed `max_hours`: the reader accepts it and the captain refuses each occurrence, recording why |
//! | `cooldown_hours` | Optional, zero or more, default `0` (none): an occurrence is skipped when a burst ended within this long before it |
//! | `gate` | Optional: the utilisation policy an occurrence must pass. See below |
//!
//! Every key in `schedule` and `gate` must be one of these: unknown keys are
//! malformed there, so a typo such as `hour` never quietly means a default.
//! (The `burst` block itself still leaves unknown keys to their own readers.)
//!
//! **Calendar and time zone.** One entry is one weekly occurrence. Each
//! occurrence's identity is the instant it was scheduled to start, UTC, for
//! example `2026-12-22T14:00:00Z`. An occurrence falls due at that instant and
//! the captain decides it **once**, at its first sweep at or after it, under
//! the ledger lock: a repeated, a concurrent and a restarted evaluation of the
//! same occurrence add nothing. Two entries, and the same entry in two
//! different weeks, are separate occurrences.
//!
//! **Interrupted and missed windows.** An occurrence's window is
//! `[scheduled start, scheduled start + hours)`. Reached late but inside its
//! window, it starts at once and still ends at the window's end. First
//! reached after its window (the captain was down, or the schedule was
//! added later): it is skipped as `window_missed`, never started. `burst off`
//! ends a scheduled interval and the occurrence is not reopened, not even
//! after a restart; a restart by itself ends nothing, since the deadline is
//! absolute. An older occurrence that a later one of the same entry has
//! superseded is never evaluated: no record. The history is the captain
//! host's own, so a captain moved mid-window finds no record of the first
//! host's decisions.
//!
//! **The gate** weighs the captain's own token-pool probe, the same `.ranking`
//! and weekly sidecar its heartbeat publishes ([`crate::tokens_pool::ranking_weekly`]):
//!
//! | Key | Contract |
//! |---|---|
//! | `utilization_below` | Required, a fraction (`0.6` is 60%): every weighed account's measured 7-day utilisation must be **below** it. At exactly the threshold the occurrence is skipped |
//! | `accounts` | Optional, a non-empty list of unique account names: the accounts weighed. When omitted, every account the pool's `.ranking` names is weighed |
//! | `weekly_reset_required` | Optional, default `false`: each weighed account's reading must carry its 7-day reset, and that reset must still lie ahead of the occurrence. `.ranking`'s own reset column is the *binding* window (5h for an account that is not exhausted), so it is never taken as a weekly reset |
//! | `max_age_minutes` | Optional, at least one second, default `60`: the probe may be at most this old at the occurrence |
//!
//! The rules, in the order they are applied, each a recorded skip when it
//! fails:
//!
//! 1. **Missing**: there is no weekly sidecar beside `.ranking`, or it was
//!    superseded by a newer `.ranking` (see the sidecar's own freshness rule)
//!    — `no_observation`.
//! 2. **Stale**: the sidecar's `written_at` is older than `max_age_minutes`
//!    — `stale_observation`.
//! 3. **Selection**: the named accounts, or every `.ranking` account; in
//!    name order. One with no weekly reading (its probe failed, or only its
//!    5h usage is known) fails the occurrence — `missing_reading`.
//! 4. **Weekly reset**, when required: a reading with no 7-day reset, or one
//!    whose reset has passed, fails it — `weekly_reset`.
//! 5. **Utilisation**: the largest reading is not below the threshold —
//!    `utilization`.
//!
//! There is no averaging: one hot or unknown account is enough to skip. A
//! fleet that wants a burst regardless names the accounts that matter, or
//! omits the gate. An eligible reading between occurrences starts nothing.
//!
//! The section is optional and is validated here, by its reader, as
//! `dispatch.dispatchers` ([`super::dispatchers`]) and `loom_min_version`
//! ([`super::floor`]) are: a store without it has no definition
//! (`Ok(None)`), and a malformed one is an error that refuses every burst
//! request — and every scheduled occurrence — but never stops the roster,
//! run-state or tier readers.

use anyhow::{anyhow, bail, Result};
use chrono::{Duration, Weekday};
use serde_json::Value;

use super::compiled::Compiled;

#[path = "burst_overlay.rs"]
mod overlay;
pub(crate) use overlay::validate as validate_overlay;

/// Maximum interval a captain may configure or a crew may accept from its own clock.
pub(crate) const MAX_BURST_LENGTH: Duration = Duration::hours(24);

/// The top-level `fleet.json` key.
pub const KEY: &str = "burst";

/// The keys of a `schedule` object.
const SCHEDULE_KEYS: [&str; 4] = ["weekly", "hours", "cooldown_hours", "gate"];
/// The keys of a `gate` object.
const GATE_KEYS: [&str; 4] = [
    "utilization_below",
    "accounts",
    "weekly_reset_required",
    "max_age_minutes",
];

/// How old the pool probe may be at an occurrence when the gate names no
/// [`Gate::max_age`]: one hour.
pub const DEFAULT_MAX_AGE: Duration = Duration::minutes(60);

/// What the store says a burst is.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    /// The config overlay crew daemons apply while a burst is active.
    pub overlay: Value,
    /// The length of an interval started without an explicit one.
    pub default_length: Duration,
    /// The longest an interval may be, from its start to its deadline.
    pub max_length: Duration,
    /// The calendar the captain runs on its own (#17559). `None` in a
    /// manual-only store: only `burst on` starts a burst.
    pub schedule: Option<Schedule>,
}

/// The store's burst calendar (#17559).
#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    /// One entry per weekly occurrence.
    pub weekly: Vec<Weekly>,
    /// How long each occurrence runs.
    pub length: Duration,
    /// An occurrence is skipped when a burst ended within this long before
    /// it. Zero: no cooldown.
    pub cooldown: Duration,
    /// The utilisation policy each occurrence must pass. `None`: the
    /// calendar runs whatever the pool says.
    pub gate: Option<Gate>,
}

/// One weekly occurrence: a weekday and a time, UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Weekly {
    pub weekday: Weekday,
    /// Minutes past midnight UTC, `0..=1439`.
    pub minute: u32,
}

impl Weekly {
    /// The latest instant of this entry at or before `now`: the occurrence
    /// that has fallen due.
    #[must_use]
    pub fn latest_at_or_before(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> chrono::DateTime<chrono::Utc> {
        use chrono::Datelike as _;
        let back =
            (now.weekday().num_days_from_monday() + 7 - self.weekday.num_days_from_monday()) % 7;
        let date = now.date_naive() - chrono::Days::new(u64::from(back));
        let at = date
            .and_hms_opt(self.minute / 60, self.minute % 60, 0)
            .map_or(now, |at| at.and_utc());
        // A later time today has not been reached: last week's.
        if at > now {
            at - chrono::Days::new(7)
        } else {
            at
        }
    }

    /// `tue 14:00`.
    #[must_use]
    pub fn describe(&self) -> String {
        format!("{} {:02}:{:02}", day_name(self.weekday), self.minute / 60, self.minute % 60)
    }
}

/// An optional utilisation policy a scheduled occurrence must pass.
#[derive(Debug, Clone, PartialEq)]
pub struct Gate {
    /// The pool accounts weighed; empty means every account the pool's
    /// `.ranking` names.
    pub accounts: Vec<String>,
    /// Every weighed account's measured 7-day utilisation must be below this.
    pub utilization_below: f64,
    /// Each reading must carry a 7-day reset that still lies ahead.
    pub weekly_reset_required: bool,
    /// The probe may be at most this old at the occurrence.
    pub max_age: Duration,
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
    validate_overlay(&overlay)?;
    let default_length = length(block.get("default_hours"), "default_hours")?;
    let max_length = length(block.get("max_hours"), "max_hours")?;
    if max_length > MAX_BURST_LENGTH {
        bail!("`{KEY}.max_hours` exceeds the 24-hour burst limit");
    }
    if default_length > max_length {
        bail!("`{KEY}.default_hours` is longer than `{KEY}.max_hours`");
    }
    let schedule = match block.get("schedule").filter(|v| !v.is_null()) {
        Some(value) => Some(Schedule::read(value, default_length)?),
        None => None,
    };
    Ok(Some(Definition {
        overlay,
        default_length,
        max_length,
        schedule,
    }))
}

fn length(value: Option<&Value>, key: &str) -> Result<Duration> {
    let value = value.ok_or_else(|| anyhow!("`{KEY}.{key}` is missing"))?;
    value
        .as_f64()
        .and_then(hours)
        .ok_or_else(|| anyhow!("`{KEY}.{key}` must be a number of hours above zero, got {value}"))
}

/// The keys of `object`, or the error naming `path` as a non-object.
fn keys<'a>(object: &'a Value, path: &str) -> Result<&'a serde_json::Map<String, Value>> {
    object
        .as_object()
        .ok_or_else(|| anyhow!("`{path}` must be an object, got {object}"))
}

/// Refuse a key of `object` this reader does not know.
fn only_known(object: &serde_json::Map<String, Value>, path: &str, known: &[&str]) -> Result<()> {
    match object.keys().find(|k| !known.contains(&k.as_str())) {
        Some(unknown) => bail!("`{path}.{unknown}` is not a key this reader knows: {known:?}"),
        None => Ok(()),
    }
}

impl Schedule {
    const PATH: &'static str = "burst.schedule";

    /// Read the schedule from `value`; an omitted `hours` is `default_length`.
    fn read(value: &Value, default_length: Duration) -> Result<Self> {
        let object = keys(value, Self::PATH)?;
        only_known(object, Self::PATH, &SCHEDULE_KEYS)?;
        let weekly = object
            .get("weekly")
            .ok_or_else(|| anyhow!("`burst.schedule.weekly` is missing"))?;
        let weekly = match weekly {
            Value::String(one) => vec![parse_weekly(one)?],
            Value::Array(list) if !list.is_empty() => list
                .iter()
                .map(|e| e.as_str().ok_or_else(|| bad_entry(&e.to_string())).and_then(parse_weekly))
                .collect::<Result<_>>()?,
            _ => bail!("`burst.schedule.weekly` must be an entry or a non-empty list of them, got {weekly}"),
        };
        if let Some(duplicate) = weekly
            .iter()
            .enumerate()
            .find_map(|(i, w)| weekly[..i].iter().any(|o| o == w).then_some(w))
        {
            bail!("`burst.schedule.weekly` lists {} twice", duplicate.describe());
        }
        let length = match object.get("hours") {
            Some(_) => length(object.get("hours"), "schedule.hours")?,
            None => default_length,
        };
        let cooldown = match object.get("cooldown_hours") {
            None => Duration::zero(),
            Some(value) => {
                let not_hours = || {
                    anyhow!("`burst.schedule.cooldown_hours` must be a number of hours, zero or more, got {value}")
                };
                let count = value
                    .as_f64()
                    .filter(|h| h.is_finite() && *h >= 0.0)
                    .ok_or_else(not_hours)?;
                if count == 0.0 {
                    Duration::zero()
                } else {
                    hours(count).ok_or_else(not_hours)?
                }
            }
        };
        let gate = match object.get("gate").filter(|v| !v.is_null()) {
            Some(value) => Some(Gate::read(value)?),
            None => None,
        };
        Ok(Self {
            weekly,
            length,
            cooldown,
            gate,
        })
    }
}

impl Gate {
    const PATH: &'static str = "burst.schedule.gate";

    fn read(value: &Value) -> Result<Self> {
        let object = keys(value, Self::PATH)?;
        only_known(object, Self::PATH, &GATE_KEYS)?;
        let utilization_below = object
            .get("utilization_below")
            .ok_or_else(|| anyhow!("`burst.schedule.gate.utilization_below` is missing"))?;
        let utilization_below = utilization_below
            .as_f64()
            .filter(|u| (0.0..=1.0).contains(u))
            .ok_or_else(|| {
                anyhow!(
                    "`burst.schedule.gate.utilization_below` must be a fraction between 0 and 1, got {utilization_below}"
                )
            })?;
        let accounts = match object.get("accounts") {
            None => Vec::new(),
            Some(Value::Array(list)) if !list.is_empty() => {
                let accounts: Vec<String> = list
                    .iter()
                    .map(|a| {
                        a.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .ok_or_else(|| anyhow!("`burst.schedule.gate.accounts` must list account names, got {a}"))
                    })
                    .collect::<Result<_>>()?;
                if let Some(duplicate) = accounts.iter().enumerate().find_map(|(i, a)| accounts[..i].contains(a).then_some(a)) {
                    bail!("`burst.schedule.gate.accounts` lists {duplicate:?} twice");
                }
                accounts
            }
            Some(other) => bail!("`burst.schedule.gate.accounts` must be a non-empty list of account names, got {other}"),
        };
        let weekly_reset_required = match object.get("weekly_reset_required") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(other) => bail!(
                "`burst.schedule.gate.weekly_reset_required` must be true or false, got {other}"
            ),
        };
        let max_age = match object.get("max_age_minutes") {
            None => DEFAULT_MAX_AGE,
            Some(value) => value
                .as_f64()
                .and_then(|m| in_seconds(60.0, m))
                .ok_or_else(|| anyhow!("`burst.schedule.gate.max_age_minutes` must be a number of minutes above zero, got {value}"))?,
        };
        Ok(Self {
            accounts,
            utilization_below,
            weekly_reset_required,
            max_age,
        })
    }
}

fn bad_entry(text: &str) -> anyhow::Error {
    anyhow!("`burst.schedule.weekly` entries are `<day> <HH:MM>` in UTC, got {text:?}")
}

/// One `schedule.weekly` entry: `<day> <HH:MM>`, UTC.
fn parse_weekly(text: &str) -> Result<Weekly> {
    let text = text.trim();
    let Some((day, rest)) = text.split_once(char::is_whitespace) else {
        return Err(bad_entry(text));
    };
    let rest = rest.trim();
    let mut chars = rest.chars();
    let time: String = chars.by_ref().take(5).collect();
    let zone: String = chars.collect();
    if time.len() != 5 || !time.is_ascii() {
        return Err(bad_entry(text));
    }
    match zone.trim().to_ascii_uppercase().as_str() {
        "" | "Z" | "UTC" => {}
        other => bail!(
            "`burst.schedule.weekly` is UTC only: {other:?} is not a time zone it reads, in {text:?}"
        ),
    }
    let weekday = match day.to_ascii_lowercase().as_str() {
        "mon" | "monday" => Weekday::Mon,
        "tue" | "tuesday" => Weekday::Tue,
        "wed" | "wednesday" => Weekday::Wed,
        "thu" | "thursday" => Weekday::Thu,
        "fri" | "friday" => Weekday::Fri,
        "sat" | "saturday" => Weekday::Sat,
        "sun" | "sunday" => Weekday::Sun,
        _ => bail!("`burst.schedule.weekly` names no day of the week: {day:?} (mon..sun, or a full name), in {text:?}"),
    };
    let bytes = time.as_bytes();
    let two = |from: usize| match bytes.get(from..from + 2) {
        Some([tens @ b'0'..=b'9', ones @ b'0'..=b'9']) => {
            Some(u32::from(tens - b'0') * 10 + u32::from(ones - b'0'))
        }
        _ => None,
    };
    let (hour, minute) = match (two(0), bytes[2], two(3)) {
        (Some(hour), b':', Some(minute)) if hour <= 23 && minute <= 59 => (hour, minute),
        _ => bail!(
            "`burst.schedule.weekly` names no time of day: {rest:?} (`HH:MM`, 24-hour clock, UTC)"
        ),
    };
    Ok(Weekly {
        weekday,
        minute: hour * 60 + minute,
    })
}

/// `hours` as a length to the whole second. `None` unless it is finite, at
/// least one second, and small enough to add to a date.
#[must_use]
pub fn hours(hours: f64) -> Option<Duration> {
    in_seconds(3600.0, hours)
}

/// `count` units of `unit_seconds`, as [`hours`] bounds one.
fn in_seconds(unit_seconds: f64, count: f64) -> Option<Duration> {
    let seconds = (count * unit_seconds).round();
    // Ten thousand years: far past any deadline, and well inside what a
    // `DateTime` can hold, so adding it never overflows.
    if !(1.0..=315_576_000_000.0).contains(&seconds) {
        return None;
    }
    // In range, and a whole number: the cast is exact.
    Duration::try_seconds(seconds as i64)
}

/// The day as an operator writes it: `tue`.
#[must_use]
pub fn day_name(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "mon",
        Weekday::Tue => "tue",
        Weekday::Wed => "wed",
        Weekday::Thu => "thu",
        Weekday::Fri => "fri",
        Weekday::Sat => "sat",
        Weekday::Sun => "sun",
    }
}

#[cfg(test)]
#[path = "tests/burst_tests.rs"]
mod tests;
