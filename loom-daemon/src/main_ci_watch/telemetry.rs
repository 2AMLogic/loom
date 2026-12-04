//! The producer of `main_ci_watch.event` (#16710): one record when a watch
//! ties a merge, one when its revert lands, one when it cannot conclude —
//! each at most once per watch, whatever the tick replays.
//!
//! The dedupe is the record store's `seen/` marker ([`Store::mark`], created
//! with `create_new`), written *before* the record is emitted: a second tick,
//! a replayed step or a daemon restart finds the marker and emits nothing.
//! That ordering is the one `forge_merge_queue::events` uses for its queue
//! events: if the emit cannot happen (a short-lived CLI process has no ops
//! sink) the marker still stands, and the alternative — emitting twice to
//! avoid losing one — is the worse failure for a record that counts merges.
//!
//! No forge read is involved: everything is already on the watch.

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

/// Emit `event` for `w`, unless this store already emitted it.
pub fn emit(store: &Store, w: &Watch, event: Event, now: DateTime<Utc>) {
    let Some(landed) = w.landed.as_ref() else {
        return;
    };
    let key = format!("{}-{}-{}", event.token(), w.pr, landed.commit);
    match store.mark(&key) {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            log::warn!(
                "main_ci_watch: could not mark the `{}` event of PR #{} — not emitting it \
                 twice ({e})",
                event.token(),
                w.pr
            );
            return;
        }
    }
    let Some(record) = record(w, event, now) else {
        return;
    };
    crate::observability::ops::emit_record(crate::telemetry::TelemetryRecord::MainCiWatch(record));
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
            required: Some(vec!["CI Result".into()]),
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
    fn each_event_is_emitted_once_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::for_root(dir.path());
        let (_, emitted) = crate::observability::ops::capture::capture(|| {
            for _ in 0..2 {
                emit(&store, &watch(), Event::Landed, now());
            }
            // A restart: the same store, read afresh.
            let store = Store::for_root(dir.path());
            emit(&store, &watch(), Event::Landed, now());
            emit(&store, &watch(), Event::Reverted, now());
        });
        let of = |event: &str| {
            emitted
                .records
                .iter()
                .filter(|r| {
                    matches!(r, crate::telemetry::TelemetryRecord::MainCiWatch(r) if r.event == event)
                })
                .count()
        };
        assert!(of("landed") <= 1, "a replayed landing never emits twice");
        // With a valid build provenance: exactly one landing and one revert;
        // without one (some test builds) the kind emits nothing at all.
        assert!(
            matches!((of("landed"), of("reverted")), (0, 0) | (1, 1)),
            "got ({}, {})",
            of("landed"),
            of("reverted")
        );
    }
}
