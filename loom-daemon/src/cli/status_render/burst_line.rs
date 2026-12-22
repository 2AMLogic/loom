//! The `Burst:` line on `loom-daemon status` (#17560).
//!
//! A sibling module of `status_render.rs`. The fleet burst as this daemon
//! applies it, from the overlay in force (read live by the daemon for every
//! status build), so an operator comparing runs sees the deadline the crew
//! keeps — and sees the baseline as soon as this host's clock reaches it,
//! whether or not the captain says so. The interval's own story (who, why,
//! since when) is `loom-daemon burst status`, on the captain.

use crate::types::BurstView;

/// Render the one-line burst summary. `None` is a pre-#17560 daemon,
/// reported as `unknown`, never as `baseline`.
pub fn render(burst: Option<&BurstView>) -> String {
    let Some(burst) = burst else {
        return "Burst:         unknown (older daemon binary — restart to pick up #17560)"
            .to_string();
    };
    if burst.active {
        return format!("Burst:         {}", burst.describe());
    }
    "Burst:         baseline (no fleet burst in force on this host)".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone as _, Utc};

    fn active() -> BurstView {
        BurstView {
            active: true,
            interval: Some("20261221T090000Z-1".to_string()),
            until: Some(Utc.with_ymd_and_hms(2026, 12, 21, 10, 0, 0).unwrap()),
        }
    }

    /// The deadline is printed exactly as `burst status` writes it, so the
    /// two surfaces can be compared by eye or by a script.
    #[test]
    fn active_names_the_deadline_exactly_as_burst_status_writes_it() {
        let line = render(Some(&active()));
        assert_eq!(line, "Burst:         active until 2026-12-21T10:00:00Z");
    }

    #[test]
    fn baseline_and_an_older_daemon_read_differently() {
        assert_eq!(
            render(Some(&BurstView::default())),
            "Burst:         baseline (no fleet burst in force on this host)"
        );
        // A view that is not active says baseline whatever else it carries.
        let mut lapsed = active();
        lapsed.active = false;
        assert!(render(Some(&lapsed)).starts_with("Burst:         baseline"));
        assert!(render(None).starts_with("Burst:         unknown"), "never baseline");
    }

    /// A pre-#17560 payload (no `burst` key) parses as `None`, and a baseline
    /// view serializes without a deadline an older client could mistake for
    /// an active one.
    #[test]
    fn the_wire_shape_distinguishes_absent_from_baseline() {
        let absent: BurstView =
            serde_json::from_str(r#"{"active":false}"#).expect("no optional keys needed");
        assert!(!absent.active && absent.until.is_none());
        assert_eq!(serde_json::to_string(&BurstView::default()).unwrap(), r#"{"active":false}"#);
        assert_eq!(
            serde_json::to_string(&active()).unwrap(),
            r#"{"active":true,"interval":"20261221T090000Z-1","until":"2026-12-21T10:00:00Z"}"#
        );
    }
}
