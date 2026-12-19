//! Reset-aligned cooldowns for the API-key pool (issue #11286 item 2).
//!
//! # The gap this closes
//!
//! Before this module every automatic mark used a fixed horizon:
//! [`Classification::default_cooldown_secs`] — 6 h for `Exhausted`, 60 s for
//! `RateLimited`. Neither follows the provider's real window. A Z.ai coding
//! plan binds on a **weekly** cap (2am#996), so a seat that hit it was retried
//! every 6 h all week; and a seat whose 5-hour window reset after 5 h still
//! sat out the full 6 h.
//!
//! The horizon is now resolved in a fixed order ([`resolve_cooldown`]):
//!
//! 1. **A reset instant the provider itself printed** ([`parse_reset_at`]) —
//!    a JSON `reset_at`-style field, a `retry-after` value, or a prose
//!    `… will reset at <timestamp>` line. Applies to both `Exhausted` and
//!    `RateLimited`: the provider's own word on when it recovers is the best
//!    fact available whatever the needle was.
//! 2. **The next UTC month start** — for the Google monthly spend-cap shape
//!    only (#14933, [`super::classify::is_monthly_spend_cap`]): computed from
//!    the calendar, not parsed from text, and therefore the one horizon
//!    exempt from [`MAX_RESET_HORIZON_SECS`] (a month is up to 31 days; the
//!    bound exists to catch a misread stamp, and there is no stamp).
//! 3. **The account's configured plan window** (`exhaustionWindowSecs` in the
//!    provider's `.limits.json`, set with `api-keys limit --exhaustion-window`)
//!    — `Exhausted` only. The plan limit is *configured, not probed*: no
//!    provider here offers a cheap, plan-safe usage probe.
//! 4. **The classification's default** — the pre-#11286 behaviour, so an
//!    account with neither keeps working exactly as before.
//!
//! A credential failure never gets a horizon at all (see [`super::classify`]).
//!
//! # What is live and what is still inference
//!
//! Real Z.ai output was captured on 2026-11-16 (#12395; the constants are in
//! [`super::classify`]). It showed two things the synthetic fixtures had not:
//!
//! * The reset instant arrives **inside JSON string values** (`error.data.
//!   message`, and again in the escaped `responseBody`), never as a reset
//!   field. Reading the raw line as prose left the time glued to the JSON
//!   that follows it (`01:52:07","statusCode":429,…`), nothing parsed, and
//!   every mark took the default cooldown. String values are now read as
//!   prose themselves, and a stamp token is cut at its first non-stamp byte.
//! * The stamp has no timezone and is in the provider's wall clock, **UTC+8**.
//!   The response says so itself: its `x-log-id` opens with the request time
//!   in that clock while its `date` header gives the same instant in GMT.
//!   When an event carries both, the difference is the offset applied to a
//!   timezone-less stamp ([`wall_clock_offset_secs`]). Nothing is assumed
//!   about a provider by name.
//!
//! The other shapes (RFC 3339 instants, epoch seconds/milliseconds,
//! `retry-after` seconds, reset fields) remain generic and unobserved; their
//! fixtures are synthetic and say so.
//!
//! # Fail-safe direction
//!
//! A parsed horizon is used only when it is in the future and no further than
//! [`MAX_RESET_HORIZON_SECS`] out (a weekly cap plus a day of slack);
//! anything else falls through to the configured or default window rather
//! than inventing a hold. A timezone-less timestamp with no offset evidence
//! beside it is read as **UTC**: the providers in scope are east of UTC
//! (Z.ai/Zhipu), so a UTC reading is never *earlier* than the true instant —
//! the error, if any, holds a seat a little long rather than re-selecting it
//! before it has recovered. The offset evidence is used only when it is a
//! whole number of quarter hours within fourteen hours of UTC.
//!
//! Last match wins, as in [`crate::tokens_pool::codex_reset`]: the provider's
//! fatal refusal is the last thing written before the harness gives up.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

use super::classify::Classification;

/// Furthest a parsed reset instant may lie in the future: a weekly cap plus a
/// day of slack. Beyond that the text is more likely a misread than a window.
pub const MAX_RESET_HORIZON_SECS: u64 = 8 * 24 * 3600;

/// JSON keys whose value is an **absolute** reset instant.
const ABSOLUTE_KEYS: &[&str] = &[
    "reset_at",
    "resets_at",
    "resetat",
    "reset_time",
    "resettime",
    "next_reset_time",
    "nextresettime",
    "next_reset_at",
];

/// JSON keys whose value is **seconds from now**.
const RELATIVE_KEYS: &[&str] = &["retry_after", "retryafter", "retry-after"];

/// Prose phrases that introduce an absolute instant. Matched lowercase.
const ABSOLUTE_PHRASES: &[&str] = &["will reset at", "resets at", "reset at", "reset time:"];

/// Prose phrases that introduce a relative number of seconds. Matched
/// lowercase.
const RELATIVE_PHRASES: &[&str] = &["retry-after:", "retry-after=", "retry after"];

/// Where a resolved cooldown came from — rendered into the mark's operator
/// detail so `api-keys list` can say *why* a seat is held as long as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CooldownSource {
    /// The provider printed a reset instant ([`parse_reset_at`]).
    ProviderReset,
    /// The next UTC month start after `now` — the computed horizon for the
    /// Google monthly spend-cap shape (#14933). The one source exempt from
    /// [`MAX_RESET_HORIZON_SECS`]: the instant is derived from the calendar,
    /// not read from text, so the plausibility bound that guards against a
    /// misread stamp does not apply.
    MonthStart,
    /// The account's configured `exhaustionWindowSecs`.
    ConfiguredWindow,
    /// [`Classification::default_cooldown_secs`].
    Default,
}

impl CooldownSource {
    #[must_use]
    pub(crate) fn uses_zai_backoff(self, provider: &str, class: Classification) -> bool {
        provider == "zai" && class == Classification::RateLimited && self == Self::Default
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ProviderReset => "provider-reported reset",
            Self::MonthStart => "next month start (UTC)",
            Self::ConfiguredWindow => "configured plan window",
            Self::Default => "default cooldown",
        }
    }
}

/// The cooldown (seconds from `now`) a mark of `classification` should carry,
/// and where it came from — or `None` when the classification must not mark
/// at all (a credential failure). See the module docs for the order.
///
/// `provider_text` must already be the provider's/harness's own words (for a
/// launch log, [`super::classify::provider_lines`]) — never an agent
/// transcript, which could otherwise *extend* a hold by quoting a date.
#[must_use]
pub fn resolve_cooldown(
    classification: Classification,
    provider_text: &str,
    now: u64,
    configured_window: Option<u64>,
) -> Option<(u64, CooldownSource)> {
    resolve_horizon(
        classification,
        parse_reset_at(provider_text, now),
        classification == Classification::Exhausted
            && super::classify::is_monthly_spend_cap(provider_text),
        now,
        configured_window,
    )
}

/// The cooldown facts a launch receipt can retain without the provider text.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct CooldownEvidence {
    reset_lines: Vec<ResetLine>,
    monthly_spend_cap: bool,
}

impl CooldownEvidence {
    pub(super) fn from_text(classification: Classification, text: &str) -> Self {
        let offset = text_wall_clock_offset_secs(text).unwrap_or(0);
        Self {
            reset_lines: text
                .lines()
                .rev()
                .filter_map(|line| ResetLine::parse(line, offset))
                .collect(),
            monthly_spend_cap: classification == Classification::Exhausted
                && super::classify::is_monthly_spend_cap(text),
        }
    }

    pub(super) fn resolve(
        &self,
        classification: Classification,
        now: u64,
        configured_window: Option<u64>,
    ) -> Option<(u64, CooldownSource)> {
        let reset = self.reset_lines.iter().find_map(|line| line.resolve(now));
        resolve_horizon(classification, reset, self.monthly_spend_cap, now, configured_window)
    }
}

fn resolve_horizon(
    classification: Classification,
    provider_reset: Option<u64>,
    monthly_spend_cap: bool,
    now: u64,
    configured_window: Option<u64>,
) -> Option<(u64, CooldownSource)> {
    let fallback = classification.default_cooldown_secs()?;
    if let Some(at) = provider_reset {
        return Some(((at - now).max(1), CooldownSource::ProviderReset));
    }
    // A monthly spend-cap refusal recovers at the next UTC month start
    // (#14933), which outranks the configured window: the calendar fact is
    // more specific than a generic configured guess. Computed, never parsed,
    // so `MAX_RESET_HORIZON_SECS` deliberately does not bound it.
    if monthly_spend_cap {
        if let Some(at) = next_utc_month_start(now) {
            return Some(((at - now).max(1), CooldownSource::MonthStart));
        }
    }
    match (classification, configured_window.filter(|secs| *secs > 0)) {
        (Classification::Exhausted, Some(window)) => {
            Some((window, CooldownSource::ConfiguredWindow))
        }
        _ => Some((fallback, CooldownSource::Default)),
    }
}

/// The first day of the next UTC month, at 00:00:00, strictly after `now`
/// (#14933): when `now` is itself a month start, the month after. `None` only
/// when `now` cannot be read as a calendar instant (not reachable for a real
/// epoch-seconds value); the caller then falls through to the configured or
/// default window rather than guessing.
fn next_utc_month_start(now: u64) -> Option<u64> {
    use chrono::{Datelike, NaiveDate};
    let seen = chrono::DateTime::from_timestamp(i64::try_from(now).ok()?, 0)?;
    let (year, month) = (seen.year(), seen.month());
    let (year, month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let midnight = NaiveDate::from_ymd_opt(year, month, 1)?.and_hms_opt(0, 0, 0)?;
    u64::try_from(midnight.and_utc().timestamp()).ok()
}

/// The account's configured plan window, or `None` when no source declares
/// one or neither can be read: the host's `.limits.json`, or the calling
/// workspace's `runtimes.apiKeyLimits` block (#14932), whose value is the one
/// used when both declare a window. Unreadable degrades to the default
/// horizon rather than refusing the mark: a mark with the default cooldown is
/// still strictly better than no mark.
#[must_use]
pub fn configured_window(
    root: &std::path::Path,
    provider: &str,
    account: &str,
    configured: &super::limits::ConfiguredLimits,
) -> Option<u64> {
    super::limits::effective_limits(root, provider, configured)
        .ok()?
        .get(account)
        .and_then(|limits| limits.limits.exhaustion_window_secs)
}

/// The **last** plausible reset instant (Unix seconds) `text` names, or
/// `None`. See the module docs for the recognised shapes and the plausibility
/// window.
#[must_use]
pub fn parse_reset_at(text: &str, now: u64) -> Option<u64> {
    // Offset evidence the text carries outside any one event: the egress proxy
    // hands over a bare error body followed by `date:` / `x-log-id:` header
    // lines. An event that proves its own offset uses that instead.
    let text_offset = text_wall_clock_offset_secs(text).unwrap_or(0);
    text.lines()
        .rev()
        .find_map(|line| ResetLine::parse(line, text_offset)?.resolve(now))
}

fn plausible(at: u64, now: u64) -> bool {
    at > now && at - now <= MAX_RESET_HORIZON_SECS
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
enum ResetDirective {
    At(u64),
    After(u64),
}

impl ResetDirective {
    fn at(self, now: u64) -> u64 {
        match self {
            Self::At(at) => at,
            Self::After(secs) => now.saturating_add(secs),
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum JsonDirective {
    Plausible(ResetDirective),
    // A relative field takes precedence over the rest of this line even
    // when the outer horizon bound rejects it.
    RelativeField(u64),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ResetLine {
    json: Vec<JsonDirective>,
    prose: Option<ResetDirective>,
}

impl ResetLine {
    fn parse(line: &str, text_offset: i64) -> Option<Self> {
        let mut offset = text_offset;
        let mut json = Vec::new();
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            if let Ok(mut value) = serde_json::from_str::<Value>(trimmed) {
                offset = wall_clock_offset_secs(&value).unwrap_or(text_offset);
                // OpenCode puts the raw provider JSON inside its native error
                // envelope. Keep the envelope's header context for the body.
                if value["type"] == "error" {
                    if let Some(encoded) = value.pointer_mut("/error/data/responseBody") {
                        if let Some(body) = encoded
                            .as_str()
                            .and_then(|text| serde_json::from_str::<Value>(text).ok())
                            .filter(Value::is_object)
                        {
                            *encoded = body;
                        }
                    }
                }
                json_directives(&value, offset, &mut json);
            }
        }
        let prose = prose_reset(line, offset);
        (!json.is_empty() || prose.is_some()).then_some(Self { json, prose })
    }

    fn resolve(&self, now: u64) -> Option<u64> {
        let at = self
            .json
            .iter()
            .find_map(|directive| match directive {
                JsonDirective::Plausible(directive) => {
                    let at = directive.at(now);
                    plausible(at, now).then_some(at)
                }
                JsonDirective::RelativeField(secs) => Some(now.saturating_add(*secs)),
            })
            .or_else(|| self.prose.map(|directive| directive.at(now)))?;
        plausible(at, now).then_some(at)
    }
}

/// Header name of the response time in GMT, and of the provider's log id.
pub const CLOCK_HEADERS: [&str; 2] = ["date", "x-log-id"];

/// [`wall_clock_offset_secs`] for evidence written as `<header>: <value>`
/// lines (the egress proxy's reset text). The last line of each name wins.
fn text_wall_clock_offset_secs(text: &str) -> Option<i64> {
    let header = |wanted: &str| {
        text.lines().rev().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case(wanted)
                .then(|| value.trim())
        })
    };
    offset_between(header(CLOCK_HEADERS[0])?, header(CLOCK_HEADERS[1])?)
}

/// The quarter-hour offset between an RFC 2822 `date` (GMT) and a log id that
/// opens with the same request's `YYYYMMDDHHMMSS` wall-clock stamp, or `None`
/// when either is unreadable, they disagree by more than two minutes from a
/// quarter hour, or the offset is outside [`MAX_WALL_CLOCK_OFFSET_SECS`].
fn offset_between(date: &str, log_id: &str) -> Option<i64> {
    let utc = DateTime::parse_from_rfc2822(date.trim()).ok()?.timestamp();
    let local = NaiveDateTime::parse_from_str(log_id.trim().get(..14)?, "%Y%m%d%H%M%S")
        .ok()?
        .and_utc()
        .timestamp();
    let raw = local - utc;
    let offset = ((raw + raw.signum() * 450) / 900) * 900;
    ((raw - offset).abs() <= 120 && offset.abs() <= MAX_WALL_CLOCK_OFFSET_SECS).then_some(offset)
}

/// Largest wall-clock offset from UTC accepted as evidence, either side.
const MAX_WALL_CLOCK_OFFSET_SECS: i64 = 14 * 3600;

/// Seconds **east of UTC** of the provider's wall clock, when one JSON event
/// proves it: an object holding both an HTTP `date` header and an `x-log-id`
/// that opens with a `YYYYMMDDHHMMSS` stamp of the same request (the live Z.ai
/// shape, [`super::classify::CAPTURED_ZAI_WEEKLY_LIMIT_EVENT`]). `None` when
/// the pair is absent, unparseable, or not a quarter-hour offset inside
/// [`MAX_WALL_CLOCK_OFFSET_SECS`] — the caller then reads the stamp as UTC.
fn wall_clock_offset_secs(value: &Value) -> Option<i64> {
    match value {
        Value::Object(map) => {
            let header = |wanted: &str| {
                map.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(wanted))
                    .and_then(|(_, inner)| inner.as_str())
            };
            let here = header(CLOCK_HEADERS[0])
                .zip(header(CLOCK_HEADERS[1]))
                .and_then(|(date, log_id)| offset_between(date, log_id));
            here.or_else(|| map.values().find_map(wall_clock_offset_secs))
        }
        Value::Array(items) => items.iter().find_map(wall_clock_offset_secs),
        _ => None,
    }
}

/// Depth-first, last-key-first reset candidates. Resolve them later against
/// this response's original observation time, which may live in a log cursor.
fn json_directives(value: &Value, naive_offset: i64, directives: &mut Vec<JsonDirective>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map.iter().rev() {
                let key = key.to_ascii_lowercase();
                if ABSOLUTE_KEYS.contains(&key.as_str()) {
                    if let Some(at) = absolute_value(inner, naive_offset) {
                        directives.push(JsonDirective::Plausible(ResetDirective::At(at)));
                    }
                }
                if RELATIVE_KEYS.contains(&key.as_str()) {
                    if let Some(secs) = relative_value(inner) {
                        directives.push(JsonDirective::RelativeField(secs));
                    }
                }
                json_directives(inner, naive_offset, directives);
            }
        }
        Value::Array(items) => {
            for item in items.iter().rev() {
                json_directives(item, naive_offset, directives);
            }
        }
        Value::String(text) => {
            if let Some(directive) = prose_reset(text, naive_offset) {
                directives.push(JsonDirective::Plausible(directive));
            }
        }
        _ => {}
    }
}

fn absolute_value(value: &Value, naive_offset: i64) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64().and_then(epoch_from_number),
        Value::String(s) => parse_instant(s, naive_offset),
        _ => None,
    }
}

fn relative_value(value: &Value) -> Option<u64> {
    let secs = match value {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) => s.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    (secs > 0).then_some(secs)
}

/// An integer that is an absolute instant: epoch milliseconds or seconds. A
/// small integer is ambiguous (seconds-from-now? a counter?) and is refused.
fn epoch_from_number(n: u64) -> Option<u64> {
    if n >= 1_000_000_000_000 {
        Some(n / 1000)
    } else if n >= 1_000_000_000 {
        Some(n)
    } else {
        None
    }
}

/// An absolute instant in text: RFC 3339, a timezone-less
/// `YYYY-MM-DD[ T]HH:MM[:SS]`, or an epoch number. A timezone-less stamp is
/// read in the wall clock `naive_offset` seconds east of UTC — `0`, i.e. UTC,
/// unless the event proved another (see the module docs).
fn parse_instant(raw: &str, naive_offset: i64) -> Option<u64> {
    let candidate = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | ',' | ';'))
        .trim_end_matches('.');
    if let Ok(n) = candidate.parse::<u64>() {
        return epoch_from_number(n);
    }
    if let Ok(at) = DateTime::parse_from_rfc3339(candidate) {
        return u64::try_from(at.with_timezone(&Utc).timestamp()).ok();
    }
    for format in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(candidate, format) {
            return u64::try_from(naive.and_utc().timestamp() - naive_offset).ok();
        }
    }
    None
}

/// The leading run of `token` that can belong to a timestamp. A stamp quoted
/// inside JSON arrives glued to what follows it (`01:52:07","statusCode":…`,
/// or `01:52:07\"}}` in an escaped body); everything from the first byte no
/// timestamp uses is dropped.
fn stamp_prefix(token: &str) -> &str {
    // An opening quote or parenthesis is not part of the stamp either.
    let token = token.trim_start_matches(['"', '\'', '(']);
    let end = token
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | 'Z' | '+' | '.')))
        .unwrap_or(token.len());
    &token[..end]
}

fn prose_reset(line: &str, naive_offset: i64) -> Option<ResetDirective> {
    // `to_ascii_lowercase` is length-preserving, so offsets found in the
    // lowered copy index the original line.
    let lowered = line.to_ascii_lowercase();
    for phrase in ABSOLUTE_PHRASES {
        if let Some(at) = lowered.rfind(phrase) {
            let rest = line.get(at + phrase.len()..)?;
            let tokens: Vec<&str> = rest.split_whitespace().take(2).map(stamp_prefix).collect();
            // A date and a time as two tokens first, then one token alone.
            let joined = tokens.join(" ");
            if let Some(found) = parse_instant(&joined, naive_offset)
                .or_else(|| parse_instant(tokens.first()?, naive_offset))
            {
                return Some(ResetDirective::At(found));
            }
        }
    }
    for phrase in RELATIVE_PHRASES {
        if let Some(at) = lowered.rfind(phrase) {
            let rest = lowered.get(at + phrase.len()..)?;
            let digits: String = rest
                .trim_start()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(secs) = digits.parse::<u64>() {
                if secs > 0 {
                    return Some(ResetDirective::After(secs));
                }
            }
        }
    }
    None
}

#[cfg(test)]
#[path = "reset_tests.rs"]
mod tests;
