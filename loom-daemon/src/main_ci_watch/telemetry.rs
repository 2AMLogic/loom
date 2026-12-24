//! Telemetry outbox for protected merges. The watch stores a snapshot of each
//! event in the same atomic write as its transition. A sinkless CLI leaves it
//! for the daemon. Delivery is at least once, with a stable fact ID on replay.

use chrono::{DateTime, Utc};

use super::record::{Store, Watch};
use crate::telemetry::kinds::main_ci_watch::{event, MainCiWatchRecord};
use crate::telemetry::provenance::Provenance;

/// Which record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The merge was tied to the commit it became on the default branch.
    Landed,
    /// The revert landed.
    Reverted,
    /// The watch ended without a verdict or without a revert.
    Unresolved,
}

impl Event {
    fn token(self) -> &'static str {
        match self {
            Event::Landed => event::LANDED,
            Event::Reverted => event::REVERTED,
            Event::Unresolved => event::UNRESOLVED,
        }
    }
}

/// Stage the event in the record the caller is about to persist.
pub(super) fn enqueue(w: &mut Watch, event: Event, now: DateTime<Utc>) {
    if let Some(record) = record(w, event, now) {
        w.pending_events.push(record);
    }
}

/// Clear an event only after the sink durably accepts it. A crash after the
/// offer and before this save replays the original payload and timestamp.
pub(super) fn deliver(store: &Store, w: &mut Watch) {
    while let Some(event) = w.pending_events.first() {
        let record = crate::telemetry::TelemetryRecord::MainCiWatch(event.clone());
        match crate::observability::ops::offer_record_durable(record, event.at) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                log::warn!("main_ci_watch: telemetry for PR #{} will retry: {e}", w.pr);
                return;
            }
        }
        w.pending_events.remove(0);
        if let Err(e) = store.store(w) {
            log::warn!("main_ci_watch: could not save telemetry receipt for PR #{}: {e}", w.pr);
            return;
        }
    }
}

/// The telemetry record for `event` on `w`, or `None` when the watch has
/// nothing landed to tie it to (a registration that never merged).
#[must_use]
pub fn record(w: &Watch, event: Event, now: DateTime<Utc>) -> Option<MainCiWatchRecord> {
    let landed = w.landed.as_ref()?;
    let reason = (event == Event::Unresolved).then(|| {
        w.detail
            .as_deref()
            .and_then(|d| d.split(':').next())
            .filter(|t| !t.is_empty())
            .unwrap_or("unknown")
            .trim()
            .to_string()
    });
    Some(MainCiWatchRecord {
        event: event.token().to_string(),
        repo: w.repo.to_ascii_lowercase(),
        pr: u32::try_from(w.pr).ok()?,
        head: w.head.clone(),
        landed_sha: landed.commit.clone(),
        reason,
        failed: (!landed.failed.is_empty()).then(|| landed.failed.clone()),
        revert_pr: w
            .revert
            .as_ref()
            .and_then(|r| r.pr)
            .and_then(|pr| u32::try_from(pr).ok()),
        revert_sha: w.revert.as_ref().and_then(|r| r.commit.clone()),
        secs_since_landing: secs_between(&landed.merged_at, now),
        at: now,
        loom: Provenance::current(),
    })
}

/// Seconds between two RFC 3339 instants, when the first parses.
fn secs_between(from: &str, to: DateTime<Utc>) -> Option<i64> {
    let from = DateTime::parse_from_rfc3339(from).ok()?;
    Some((to - from.with_timezone(&Utc)).num_seconds().max(0))
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeZone, Utc};

    use super::*;
    use crate::main_ci_watch::record::{Landed, WatchState};

    fn watch() -> Watch {
        let mut w =
            Watch::registered("O/R", 7, &"a".repeat(40), "champion", "2026-12-03T23:00:00Z")
                .unwrap();
        w.landed = Some(Landed {
            commit: "b".repeat(40),
            merged_at: "2026-12-04T00:00:00Z".into(),
            tied_at: "2026-12-04T00:10:00Z".into(),
            base: "main".into(),
            required: Some(vec![crate::forge_wait_checks::requirements::RequiredCheck {
                context: "CI Result".into(),
                app_id: None,
            }]),
            required_failures: 0,
            failed: vec!["CI Result".into()],
        });
        w
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 4, 1, 0, 0).unwrap()
    }

    #[test]
    fn a_landing_carries_the_repository_the_pr_and_the_landed_sha() {
        let r = record(&watch(), Event::Landed, now()).unwrap();
        assert_eq!(r.event, "landed");
        assert_eq!(r.repo, "o/r");
        assert_eq!(r.pr, 7);
        assert_eq!(r.head, "a".repeat(40));
        assert_eq!(r.landed_sha, "b".repeat(40));
        assert_eq!(r.secs_since_landing, Some(3600));
        assert!(r.reason.is_none());
    }

    #[test]
    fn a_revert_is_linked_back_to_the_merge() {
        let mut w = watch();
        w.state = WatchState::Reverted;
        w.revert = Some(crate::main_ci_watch::record::Revert::new(
            "loom/revert/pr-7-b".into(),
            "2026-12-04T00:30:00Z".into(),
        ));
        w.revert.as_mut().unwrap().pr = Some(9);
        w.revert.as_mut().unwrap().commit = Some("c".repeat(40));
        let r = record(&w, Event::Reverted, now()).unwrap();
        assert_eq!(r.event, "reverted");
        assert_eq!(r.revert_pr, Some(9));
        assert_eq!(r.revert_sha, Some("c".repeat(40)));
        assert_eq!(r.landed_sha, "b".repeat(40), "the link back to the merge");
        assert_eq!(r.failed, Some(vec!["CI Result".to_string()]));
    }

    #[test]
    fn an_unresolved_watch_names_its_reason_token() {
        let mut w = watch();
        w.detail = Some("revert_conflict: the reverse of the PR's diff conflicts".into());
        let r = record(&w, Event::Unresolved, now()).unwrap();
        assert_eq!(r.reason.as_deref(), Some("revert_conflict"));
        w.detail = None;
        assert_eq!(
            record(&w, Event::Unresolved, now())
                .unwrap()
                .reason
                .as_deref(),
            Some("unknown")
        );
    }

    #[test]
    fn a_watch_with_nothing_landed_makes_no_record() {
        let w = Watch::registered("o/r", 7, &"a".repeat(40), "", "now").unwrap();
        assert!(record(&w, Event::Landed, now()).is_none());
    }

    #[test]
    fn a_sinkless_tick_leaves_the_event_for_a_restarted_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::for_root(dir.path());
        let mut w = watch();
        enqueue(&mut w, Event::Landed, now());
        store.store(&w).unwrap();
        crate::observability::ops::capture::without_global_sink(|| deliver(&store, &mut w));
        let mut saved = store.load(7).unwrap();
        let expected = saved.pending_events[0].clone();
        let (_, emitted) =
            crate::observability::ops::capture::capture(|| deliver(&store, &mut saved));
        assert_eq!(emitted.records, vec![crate::telemetry::TelemetryRecord::MainCiWatch(expected)]);
        assert!(store.load(7).unwrap().pending_events.is_empty());
    }
}
