//! Per-account weekly (7-day) utilization sidecar beside `.ranking`
//! (issue #9005).
//!
//! Every `tokens check --ranking` run already knows each Claude account's
//! rolling 7-day utilization ([`AccountResult::s7d_utilization`] — the native
//! probe's `anthropic-ratelimit-*-7d-utilization` header, or claude-monitor's
//! `ranking.json` `utilization.7d` on the monitor short-circuit), but `.ranking`
//! carries only the 5-hour axis. The telemetry collector exports that 5h axis
//! as `loom.tokens.usage_fraction`; this sidecar gives it the weekly axis
//! (`loom.tokens.usage_fraction_weekly`) so SigNoz can chart both.
//!
//! # Why a sidecar, not a fifth `.ranking` column
//!
//! Same reason as [`super::monitor_classes`]: `select::parse_ranking_line`
//! splits on `splitn(4, '|')`, so a fifth column is swallowed into
//! `limit_reset` by every reader that has not been upgraded — and `.ranking`
//! is usually the *shared* machine-level pool, read by every daemon on the
//! host whatever its version. `select_tests.rs`'s
//! `parse_ranking_line_has_no_room_for_a_fifth_per_class_column` pins that
//! ruling. The selector must never consult this data either, so it has no
//! business in the selector's hot-path format.
//!
//! # Freshness: paired with the `.ranking` it was written beside
//!
//! The sidecar is written right after `.ranking` by the same `--ranking` run
//! (see `cli::tokens_weekly_points`), so it describes the same probe. A reader
//! accepts it only while that is still true: when `.ranking` has been rewritten
//! after the sidecar (by a path that does not write this file), the sidecar is
//! describing an older probe and is treated as absent. No fixed age window —
//! the refresh cadence is configurable, and a gauge that flickered out every
//! time a refresh ran late would read as "unknown" for a healthy pool.
//!
//! # Absent, never zero
//!
//! An account whose probe returned no 7d reading (a failed probe, a legacy
//! monitor entry) is simply not written, and every read failure (file absent,
//! unparseable, wrong schema, stale) yields an empty map — the same "unknown,
//! not a fabricated value" contract `.ranking`'s `5h_util` holds.
//!
//! # The seven-day reset rides beside it (#17559)
//!
//! The sidecar also carries each account's 7-day reset (`resets`, the
//! probe's `anthropic-ratelimit-*-7d-reset`), beside the utilisation it was
//! measured against. `.ranking`'s own reset column is the **binding** window
//! (`check::limit_reset`: 5h for an account that is not exhausted), so a
//! reader that needs the weekly window — the fleet's burst schedule gate,
//! `fleet_burst::scheduler` — must take it from here, paired with the reading.
//! An older sidecar without the key reads as "no reset known", never as a
//! reset borrowed from the other window. [`observe_pool`] is that reader: the
//! sidecar and the `.ranking` beside it as one observation of the pool.
//!
//! [`AccountResult::s7d_utilization`]: super::check::AccountResult::s7d_utilization

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::check::ProbeReport;

/// Sidecar file name, beside `.ranking` in the pool directory.
pub const SIDECAR_FILE_NAME: &str = ".ranking.weekly.json";
const SIDECAR_SCHEMA: i64 = 1;
/// Slack between the sidecar's `written_at` (whole seconds) and `.ranking`'s
/// mtime before the sidecar counts as describing an older probe. The pair is
/// written back to back by one process, so this only absorbs timestamp
/// truncation and filesystem mtime granularity.
const PAIRING_SLACK_SECONDS: i64 = 60;

/// Write the weekly sidecar for `report` into `tokens_dir`, atomically.
///
/// Always written — even when no account carries a 7d reading — so a sidecar
/// from an earlier run can never outlive the probe that replaced it.
/// `unsupported` rows are left out for the same reason `.ranking` omits them.
pub fn write_weekly_utilization_sidecar(
    report: &ProbeReport,
    tokens_dir: &Path,
    now: DateTime<Utc>,
) -> std::io::Result<()> {
    let mut by_account = serde_json::Map::new();
    for account in &report.accounts {
        if account.status == "unsupported" {
            continue;
        }
        if let Some(util) = account
            .s7d_utilization
            .filter(|u| u.is_finite() && *u >= 0.0)
        {
            by_account.insert(account.name.clone(), serde_json::json!(util));
        }
    }
    // The 7-day reset of the same probe, for the account it belongs to (#17559).
    let mut resets = serde_json::Map::new();
    for account in &report.accounts {
        if account.status == "unsupported" {
            continue;
        }
        if let Some(reset) = account
            .s7d_reset
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            resets.insert(account.name.clone(), json!(reset));
        }
    }
    let payload = serde_json::json!({
        "schema": SIDECAR_SCHEMA,
        "written_at": now.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "accounts": by_account,
        "resets": resets,
    });
    super::monitor::write_ranking_text(&payload.to_string(), &tokens_dir.join(SIDECAR_FILE_NAME))
}

/// Read the sidecar [`write_weekly_utilization_sidecar`] writes:
/// `{account name -> 7d utilization (0..=1)}`.
///
/// Empty when the file is absent, unreadable, not valid JSON, an unsupported
/// schema, or older than the `.ranking` beside it (see the module doc). A
/// non-numeric, negative or non-finite value drops that one account rather
/// than the whole file.
#[must_use]
pub fn read_weekly_utilization_sidecar(tokens_dir: &Path) -> BTreeMap<String, f64> {
    read_sidecar(tokens_dir)
        .map(|sidecar| {
            sidecar
                .accounts
                .into_iter()
                .map(|(name, reading)| (name, reading.utilization))
                .collect()
        })
        .unwrap_or_default()
}

/// One account's weekly reading: its measured 7-day utilisation, and the
/// reset the probe measured it against.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeeklyReading {
    /// 7-day utilization (0..=1).
    pub utilization: f64,
    /// When the account's 7-day window resets, when the probe reported one.
    pub reset: Option<DateTime<Utc>>,
}

/// The sidecar as one probe wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct WeeklySidecar {
    /// When the `--ranking` run wrote the sidecar.
    pub written_at: DateTime<Utc>,
    /// One reading per account the probe measured a 7-day utilization for.
    pub accounts: BTreeMap<String, WeeklyReading>,
}

/// The sidecar, as [`write_weekly_utilization_sidecar`] wrote it. `None`
/// under every condition its utilisation map reads empty for: the file is
/// absent, unreadable, not valid JSON, an unsupported schema, or older than
/// the `.ranking` beside it. A non-numeric, negative or non-finite value, or
/// an unparseable reset, drops that one account rather than the whole file.
#[must_use]
pub fn read_sidecar(tokens_dir: &Path) -> Option<WeeklySidecar> {
    let raw = std::fs::read_to_string(tokens_dir.join(SIDECAR_FILE_NAME)).ok()?;
    let data = serde_json::from_str::<Value>(&raw).ok()?;
    if data.get("schema").and_then(Value::as_i64) != Some(SIDECAR_SCHEMA) {
        return None;
    }
    let written_at = data
        .get("written_at")
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())?
        .with_timezone(&Utc);
    if ranking_is_newer_than(tokens_dir, written_at) {
        return None;
    }
    let accounts = data.get("accounts").and_then(Value::as_object)?;
    let resets = data.get("resets").and_then(Value::as_object);
    let accounts = accounts
        .iter()
        .filter_map(|(name, util)| {
            let utilization = util.as_f64().filter(|u| u.is_finite() && *u >= 0.0)?;
            let reset = resets
                .and_then(|resets| resets.get(name))
                .and_then(Value::as_str)
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                .map(|dt| dt.with_timezone(&Utc));
            Some((name.clone(), WeeklyReading { utilization, reset }))
        })
        .collect();
    Some(WeeklySidecar {
        written_at,
        accounts,
    })
}

/// One account of the pool as a probe saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolAccount {
    /// The account name (the `.token` file stem).
    pub name: String,
    /// Its measured 7-day utilisation, when the probe reported one.
    pub weekly_utilization: Option<f64>,
    /// When its 7-day window resets, when the probe reported one.
    pub weekly_reset: Option<DateTime<Utc>>,
}

/// One probe of a pool: its `.ranking` rows joined to the weekly sidecar
/// written beside them.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolObservation {
    /// When the probe ran (the sidecar's `written_at`).
    pub observed_at: DateTime<Utc>,
    /// Every account `.ranking` names, in its order. An account the probe
    /// took no weekly reading of is present with `None`s: unknown, not zero.
    pub accounts: Vec<PoolAccount>,
}

/// Observe the pool in `tokens_dir` (#17559): its `.ranking` rows, each with
/// the weekly reading and reset the sidecar beside it carries. `None` when
/// there is nothing to weigh: no sidecar (or one superseded by a newer
/// `.ranking`, see the module doc), no readable `.ranking`, or a `.ranking`
/// naming no account. Never a fabricated value.
#[must_use]
pub fn observe_pool(tokens_dir: &Path) -> Option<PoolObservation> {
    let sidecar = read_sidecar(tokens_dir)?;
    let ranking = std::fs::read_to_string(tokens_dir.join(".ranking")).ok()?;
    let accounts: Vec<PoolAccount> = ranking
        .lines()
        .filter_map(super::select::parse_ranking_line)
        .map(|row| {
            let reading = sidecar.accounts.get(&row.name).copied();
            PoolAccount {
                name: row.name,
                weekly_utilization: reading.map(|r| r.utilization),
                weekly_reset: reading.and_then(|r| r.reset),
            }
        })
        .collect();
    (!accounts.is_empty()).then_some(PoolObservation {
        observed_at: sidecar.written_at,
        accounts,
    })
}

/// Whether `.ranking` in `tokens_dir` was rewritten after a sidecar stamped
/// `written_at` (beyond [`PAIRING_SLACK_SECONDS`]). An unreadable `.ranking`
/// mtime is not evidence of a newer ranking, so it does not reject the sidecar
/// — the collector reads no Claude rows without a readable `.ranking` anyway.
fn ranking_is_newer_than(tokens_dir: &Path, written_at: DateTime<Utc>) -> bool {
    let Ok(modified) = std::fs::metadata(tokens_dir.join(".ranking")).and_then(|m| m.modified())
    else {
        return false;
    };
    let ranking_mtime: DateTime<Utc> = modified.into();
    (ranking_mtime - written_at).num_seconds() > PAIRING_SLACK_SECONDS
}

#[cfg(test)]
#[path = "ranking_weekly_tests.rs"]
mod tests;
