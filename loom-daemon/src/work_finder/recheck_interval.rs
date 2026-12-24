//! The issue-declared re-check interval marker (Issue #6685):
//! `<!-- loom:recheck-interval=<value> -->` in an issue body.
//!
//! Read by the step engine's gather ([`crate::step_dispatch::gather`]) from
//! the body and `updatedAt` the listing already carries: a Builder step whose
//! issue is still inside its declared interval is left out of the draw
//! (`Exclusion::RecheckInterval`), as the retired `loom:issue` scheduling tick
//! left the issue out of its candidate queue (#17747, #17750). No forge call.

use chrono::{DateTime, Utc};
use std::time::Duration;

/// The instant the issue's self-declared minimum re-check interval stops
/// holding it (Issue #6685, #9311): `updated_at` + the `<value>` of the last
/// well-formed `<!-- loom:recheck-interval=<value> -->` marker in `body`.
///
/// `<value>` is a bare duration: an integer optionally followed by a single
/// unit suffix — `s` (seconds, the default when no suffix is given), `m`
/// (minutes), `h` (hours), or `d` (days). E.g. `<!-- loom:recheck-interval=6h -->`.
///
/// `None` when the issue declares no interval: no body, no marker, or an
/// empty/zero/malformed value; or when `updated_at` is missing or unparseable
/// — a missing half always degrades to "due", never to a silent hold. An
/// elapsed window still reports its (past) end: this names when the hold
/// cleared, not whether it still holds.
#[must_use]
pub fn recheck_interval_until(
    body: Option<&str>,
    updated_at: Option<&str>,
) -> Option<DateTime<Utc>> {
    let interval = body
        .and_then(extract_recheck_interval_marker)
        .and_then(parse_recheck_interval_value)?;
    let updated_at = DateTime::parse_from_rfc3339(updated_at?).ok()?;
    let interval = chrono::Duration::from_std(interval).ok()?;
    Some(updated_at.with_timezone(&Utc) + interval)
}

/// The marker key inside the `<!-- ... -->` comment declaring a tracker
/// issue's self-declared minimum re-check interval (Issue #6685). A
/// work-finder-only concept.
const RECHECK_INTERVAL_MARKER_KEY: &str = "loom:recheck-interval=";

/// Extract the LAST well-formed `<!-- loom:recheck-interval=<value> -->`
/// value from `body`, if any (Issue #6685).
///
/// Line-oriented and last-match-wins — the canonical marker placement is at
/// the end of the body, and a marker split across a newline is not recognized
/// (grep-line semantics). This marker is expected to appear at most once, so a single `find` per
/// line is sufficient.
fn extract_recheck_interval_marker(body: &str) -> Option<&str> {
    body.lines().rev().find_map(|line| {
        let idx = line.find(RECHECK_INTERVAL_MARKER_KEY)?;
        // Anchor to the canonical `<!-- ... -->` comment form so prose that
        // merely mentions the marker key (e.g. this very doc comment, if it
        // ever ends up quoted in an issue body) does not false-fire.
        if !line[..idx].trim_end().ends_with("<!--") {
            return None;
        }
        let after = &line[idx + RECHECK_INTERVAL_MARKER_KEY.len()..];
        let end = after.find("-->")?;
        let value = after[..end].trim();
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    })
}

/// Parse a bare duration value (`<N>[s|m|h|d]`, e.g. `6h`, `45m`, `2d`, or a
/// plain integer defaulting to seconds) into a [`Duration`] (Issue #6685).
/// `None` on empty, zero, non-numeric, an unrecognized unit suffix, or
/// overflow.
fn parse_recheck_interval_value(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let split_at = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (num_part, unit) = value.split_at(split_at);
    let num: u64 = num_part.parse().ok()?;
    if num == 0 {
        return None;
    }
    let multiplier: u64 = match unit.trim() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    num.checked_mul(multiplier).map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(value: &str) -> String {
        format!("## Context\n\nSome body text.\n\n<!-- loom:recheck-interval={value} -->\n")
    }

    fn until(value: &str, updated_at: &str) -> Option<DateTime<Utc>> {
        recheck_interval_until(Some(&body(value)), Some(updated_at))
    }

    fn at(updated_at: &str, secs: i64) -> Option<DateTime<Utc>> {
        Some(
            DateTime::parse_from_rfc3339(updated_at)
                .unwrap()
                .with_timezone(&Utc)
                + chrono::Duration::seconds(secs),
        )
    }

    #[test]
    fn marker_parsing() {
        assert_eq!(until("6h", "2026-01-01T00:00:00Z"), at("2026-01-01T00:00:00Z", 6 * 3600));
        assert_eq!(until("45m", "2026-01-01T00:00:00Z"), at("2026-01-01T00:00:00Z", 45 * 60));
        assert_eq!(until("2d", "2026-01-01T00:00:00Z"), at("2026-01-01T00:00:00Z", 2 * 86_400));
        assert_eq!(
            until("3600", "2026-01-01T00:00:00Z"),
            at("2026-01-01T00:00:00Z", 3600),
            "a bare integer defaults to seconds"
        );
        // No marker at all.
        assert_eq!(recheck_interval_until(Some("a body"), Some("2026-01-01T00:00:00Z")), None);
        // Malformed / zero / unrecognized unit — all degrade to None, never
        // an error.
        for bad in ["0h", "abc", "5w", ""] {
            assert_eq!(until(bad, "2026-01-01T00:00:00Z"), None, "{bad:?}");
        }
    }

    #[test]
    fn a_missing_half_is_due_never_a_hold() {
        assert_eq!(until("1h", "not a timestamp"), None);
        assert_eq!(
            recheck_interval_until(Some(&body("6h")), None),
            None,
            "marker but no updated_at"
        );
        assert_eq!(recheck_interval_until(None, Some("2026-01-01T00:00:00Z")), None, "no body");
    }

    /// An elapsed window still reports its (past) end: the instant names when
    /// the hold cleared, not whether it still holds.
    #[test]
    fn an_elapsed_window_reports_its_past_end() {
        let now = Utc::now();
        let two_hours_ago = now - chrono::Duration::hours(2);
        assert_eq!(
            until("1h", &two_hours_ago.to_rfc3339()),
            Some(two_hours_ago + chrono::Duration::hours(1))
        );
    }
}
