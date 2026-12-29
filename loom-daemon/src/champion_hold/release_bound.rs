//! Whether a critical-file episode still binds a PR whose `loom:blocked` is off
//! (#18013). An absent label is not a release: the default Champion profile
//! merges on `champion-hold classify` alone, so the decision the critical-file
//! tick records has to bind there too.

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{
    CRITICAL_FILE_CLEARED_MARKER, CRITICAL_FILE_HOLD_MARKER, CRITICAL_FILE_RELEASED_MARKER,
    CRITICAL_FILE_WAITING_MARKER,
};

/// The basis line of the tick's ordinary release acknowledgement.
const DECISION_BASIS: &str = "<!-- champion:release-basis state=decision -->";

/// The index of the latest critical-file state record.
fn latest<C: AsRef<str>>(trusted: &[C]) -> Option<usize> {
    trusted.iter().rposition(|c| {
        [
            CRITICAL_FILE_HOLD_MARKER,
            CRITICAL_FILE_WAITING_MARKER,
            CRITICAL_FILE_RELEASED_MARKER,
            CRITICAL_FILE_CLEARED_MARKER,
        ]
        .iter()
        .any(|m| c.as_ref().starts_with(m))
    })
}

/// A hold or a waiting notice is the latest record: nobody's release is recorded.
#[must_use]
pub fn unreleased<C: AsRef<str>>(trusted: &[C]) -> bool {
    latest(trusted).is_some_and(|i| {
        let body = trusted[i].as_ref();
        body.starts_with(CRITICAL_FILE_HOLD_MARKER)
            || body.starts_with(CRITICAL_FILE_WAITING_MARKER)
    })
}

/// When the latest record is a release acknowledgement, its creation time and
/// whether it records an operator's decision at `head`. `None` otherwise.
fn acknowledgement<'a>(records: &'a [Value], head: &str) -> Option<(&'a Value, bool)> {
    let bodies: Vec<super::Record> = records.iter().map(super::Record).collect();
    let record = &records[latest(&bodies)?];
    let body = record["body"].as_str()?;
    let recorded = crate::merge_pr::hold_state::recorded_head(body);
    body.starts_with(CRITICAL_FILE_RELEASED_MARKER).then(|| {
        let binds = body.lines().any(|l| l == DECISION_BASIS) && recorded.as_deref() == Some(head);
        (record, binds)
    })
}

/// Whether the label events are needed: a release acknowledgement stands.
#[must_use]
pub fn acknowledged(records: &[Value]) -> bool {
    acknowledgement(records, "").is_some()
}

/// Whether the standing acknowledgement no longer releases `head`: it has no
/// decision basis, was recorded at another head, or `loom:blocked` was applied
/// again after it (`events`: the PR's REST issue events). An unplaceable time
/// does not release.
#[must_use]
pub fn stale_release(records: &[Value], head: &str, events: &[Value]) -> bool {
    let Some((record, binds)) = acknowledgement(records, head) else {
        return false;
    };
    let relabeled: Option<DateTime<Utc>> = events
        .iter()
        .filter(|e| {
            e["event"].as_str() == Some("labeled")
                && e.pointer("/label/name").and_then(Value::as_str) == Some("loom:blocked")
        })
        .filter_map(|e| e["created_at"].as_str()?.parse().ok())
        .max();
    let acked = crate::comment_trust::records::created_at(record);
    !binds || relabeled.is_some_and(|at| acked.is_none_or(|a| at >= a))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "1111111111111111111111111111111111111111";

    fn ack(basis: &str) -> Value {
        json!({"created_at": "2026-01-02T00:00:00Z", "body": format!(
            "{CRITICAL_FILE_RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n{basis}"
        )})
    }

    fn relabel(at: &str) -> Value {
        json!({"event": "labeled", "created_at": at, "label": {"name": "loom:blocked"}})
    }

    #[test]
    fn a_hold_or_waiting_notice_is_unreleased_until_recorded() {
        for notice in [CRITICAL_FILE_HOLD_MARKER, CRITICAL_FILE_WAITING_MARKER] {
            assert!(unreleased(&[notice]));
            assert!(!unreleased(&[notice, CRITICAL_FILE_RELEASED_MARKER]));
            assert!(!unreleased(&[notice, CRITICAL_FILE_CLEARED_MARKER]));
        }
        assert!(!unreleased(&["clear the hold"]));
    }

    #[test]
    fn a_release_binds_one_head_and_one_label_episode() {
        let good = [ack(DECISION_BASIS)];
        assert!(!stale_release(&good, HEAD, &[relabel("2026-01-01T00:00:00Z")]));
        assert!(stale_release(&good, HEAD, &[relabel("2026-01-03T00:00:00Z")]));
        assert!(stale_release(&good, &"2".repeat(40), &[]));
        // Written before the basis rule.
        assert!(stale_release(&[ack("")], HEAD, &[]));
        assert!(!stale_release(&[], HEAD, &[]));
    }
}
