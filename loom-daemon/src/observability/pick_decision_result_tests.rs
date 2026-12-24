//! `pick.decision` `dispatch_result` (#11840): a completed work-finder tick
//! carries the canonical `loom.dispatch.result` its own [`TickReport`]
//! classifies to, beside the unchanged legacy `outcome`; role ticks and older
//! records omit it; every chunk repeats it.
//!
//! `pick.decision` `failure_class` and `queue_unobserved` (#16179): a failed
//! role tick's record carries the class its `role_tick.outcome` carries, a
//! record that observed no queue says per read path why, and both stay absent
//! everywhere else and on older records; every chunk repeats them.

use std::sync::{Arc, Mutex};

use chrono::{TimeZone, Utc};

use super::*;
use crate::observability::ops::dispatch::tick_result;
use crate::observability::ops::OpsSink;
use crate::observability::queue::QueueSink;
use crate::telemetry::TelemetryEnvelope;
use crate::work_finder::ready_queue::TickQueueRow;
use crate::work_finder::{CapacityWait, PriorityCandidate, TickReport};

fn at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap()
}

fn row(number: u32, disposition: QueueDisposition) -> TickQueueRow {
    TickQueueRow {
        key: PriorityCandidate {
            number,
            workspace_weight: 100,
            ..PriorityCandidate::default()
        },
        disposition: Some(disposition),
        detail: None,
        updated_at: None,
        held_until: None,
        story_points: None,
        step: None,
    }
}

/// A producer report: the counters the tick loop sets, plus its rows.
fn report(rows: &[(u32, QueueDisposition)], set: impl FnOnce(&mut TickReport)) -> TickReport {
    let mut report = TickReport {
        queue: rows.iter().map(|&(n, d)| row(n, d)).collect(),
        seen: rows.len(),
        dispatched: rows
            .iter()
            .filter(|(_, d)| *d == QueueDisposition::Dispatched)
            .count(),
        ..TickReport::default()
    };
    set(&mut report);
    report
}

/// What `publish_tick` builds: the report's summary, and its result
/// classified once from the report itself.
fn record_for(report: &TickReport) -> PickDecisionRecord {
    let summary = crate::work_finder::tick_summary(report, 4, at(), &[], None);
    completed_work_finder_record(
        &summary,
        "host-a",
        (at(), at()),
        (None, &[]),
        &[],
        tick_result(report),
    )
}

#[test]
fn dispatch_result_matches_the_canonical_tick_result_in_precedence_order() {
    use crate::types::QueueDisposition as Qd;
    use crate::work_finder::halt_cause::HaltCause::{Drain, MainRed};
    let halted_rows = [(1, Qd::WorkspaceHalted), (2, Qd::WorkspaceHalted)];
    // (case, report, dispatch_result, legacy outcome)
    let cases: Vec<(&str, TickReport, &str, &str)> = vec![
        (
            "dispatched wins over a hold and errors",
            report(&[(1, Qd::Dispatched), (2, Qd::DispatchError)], |r| {
                (r.halted, r.halt_causes, r.errors) = (true, vec![MainRed], 1);
            }),
            "dispatched",
            "dispatched",
        ),
        (
            "an attributed whole hold wins over errors",
            report(&halted_rows, |r| {
                (r.halted, r.halt_causes, r.errors) = (true, vec![MainRed], 1);
            }),
            "halted_main_red",
            "halted",
        ),
        (
            "a mixed-cause hold is neutral",
            report(&halted_rows, |r| {
                (r.halted, r.halt_causes) = (true, vec![MainRed, Drain]);
            }),
            "halted",
            "halted",
        ),
        (
            "a cause-less whole hold is neutral",
            report(&halted_rows, |r| r.halted = true),
            "halted",
            "halted",
        ),
        (
            "a partial hold falls through to the capacity deferral",
            report(&[(1, Qd::WorkspaceHalted), (2, Qd::DeferredCapacity)], |r| {
                (r.halted, r.halt_partial, r.halt_causes, r.deferred_capacity) =
                    (true, true, vec![Drain], 1);
            }),
            "capacity_full",
            "none_dispatched",
        ),
        (
            "an error wins over build back-off",
            report(&[(1, Qd::DispatchError), (2, Qd::DeferredBuildBackoff)], |r| {
                (r.errors, r.deferred_build_backoff) = (1, 1);
            }),
            "error",
            "none_dispatched",
        ),
        (
            "build back-off wins over capacity",
            report(&[(1, Qd::DeferredBuildBackoff), (2, Qd::DeferredCapacity)], |r| {
                (r.deferred_build_backoff, r.deferred_capacity) = (1, 1);
            }),
            "build_backoff_held",
            "none_dispatched",
        ),
        ("an empty queue", report(&[], |_| {}), "no_eligible_work", "idle"),
        (
            "capacity deferral",
            report(&[(1, Qd::DeferredCapacity), (2, Qd::Parked)], |r| {
                (r.deferred_capacity, r.skipped_labeled) = (1, 1);
            }),
            "capacity_full",
            "none_dispatched",
        ),
        (
            "a rate-limited wait reads the token a skipped tick reads (#17721)",
            report(&[(1, Qd::DeferredCapacity), (2, Qd::DeferredCapacity)], |r| {
                r.defer(CapacityWait::RateLimited);
                r.skipped_labeled = 1;
            }),
            "rate_limit_held",
            "none_dispatched",
        ),
        (
            "a spawn wait",
            report(&[(1, Qd::DeferredCapacity)], |r| r.defer(CapacityWait::SpawnWait)),
            "spawn_wait",
            "none_dispatched",
        ),
        (
            "a held write",
            report(&[(1, Qd::DeferredCapacity)], |r| r.defer(CapacityWait::WriteHeld)),
            "write_held",
            "none_dispatched",
        ),
        (
            "a draw that stopped short",
            report(&[(1, Qd::DeferredCapacity)], |r| r.defer(CapacityWait::DrawStopped)),
            "draw_stopped",
            "none_dispatched",
        ),
        (
            "every candidate skipped",
            report(&[(1, Qd::OpenPr), (2, Qd::Parked)], |r| {
                (r.skipped_pr_open, r.skipped_labeled) = (1, 1);
            }),
            "all_skipped",
            "none_dispatched",
        ),
    ];
    for (case, report, result, outcome) in cases {
        let record = record_for(&report);
        assert_eq!(
            record.dispatch_result.as_deref(),
            Some(tick_result(&report)),
            "{case}: parity with the canonical classifier"
        );
        assert_eq!(record.dispatch_result.as_deref(), Some(result), "{case}");
        assert_eq!(record.outcome, outcome, "{case}: legacy outcome unchanged");
        assert_eq!(record.candidates.len(), report.queue.len(), "{case}");
    }
}

#[test]
fn every_chunk_repeats_the_dispatch_result_and_no_candidate_is_dropped() {
    let rows: Vec<(u32, QueueDisposition)> = (1..=300)
        .map(|n| (n, QueueDisposition::DeferredCapacity))
        .collect();
    let report = report(&rows, |r| r.deferred_capacity = 300);
    let record = record_for(&report);
    let chunks = split_into_chunks(record.clone(), 4_000);
    assert!(chunks.len() > 1, "the fixture must split");
    let mut numbers = Vec::new();
    for chunk in &chunks {
        let json = serde_json::to_value(chunk).unwrap();
        assert_eq!(json["dispatch_result"], "capacity_full");
        let back: PickDecisionRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back.dispatch_result.as_deref(), Some("capacity_full"));
        assert_eq!(back.outcome, record.outcome);
        numbers.extend(back.candidates.iter().map(|c| c.number));
    }
    assert_eq!(numbers, (1..=300).collect::<Vec<u32>>());
}

#[test]
fn role_ticks_and_older_records_carry_no_dispatch_result() {
    let tick = PickTick {
        role: "judge".to_string(),
        host: "host-a".to_string(),
        tick_id: "t".to_string(),
        started_at: at(),
        ended_at: at(),
        outcome: "success".to_string(),
    };
    let role = role_record(tick, RoleTickResult::Success, RoleObservation::default(), "o/r", &[]);
    assert_eq!(role.dispatch_result, None);
    let json = serde_json::to_value(&role).unwrap();
    assert!(json.get("dispatch_result").is_none(), "absent, not null");

    // An older daemon's work-finder record: no field, read back as `None`.
    let mut old = serde_json::to_value(record_for(&report(&[], |_| {}))).unwrap();
    old.as_object_mut().unwrap().remove("dispatch_result");
    let back: PickDecisionRecord = serde_json::from_value(old).unwrap();
    assert_eq!(back.dispatch_result, None);
    assert_eq!(back.outcome, "idle");
}

#[derive(Default)]
struct Recording(Mutex<Vec<TelemetryEnvelope>>);

impl QueueSink for Recording {
    fn offer(&self, envelope: TelemetryEnvelope) {
        self.0.lock().unwrap().push(envelope);
    }
    fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()> {
        self.offer(envelope);
        Ok(())
    }
}

/// With an exporter configured, every exported chunk carries the result;
/// with none, nothing is built (`emit_work_finder` returns first).
#[test]
fn the_result_is_exported_only_through_a_configured_sink() {
    let report = report(&[(1, QueueDisposition::Dispatched)], |_| {});
    let queue = Arc::new(Recording::default());
    let sink = OpsSink::new(queue.clone(), "host-a");
    for chunk in split_into_chunks(record_for(&report), CHUNK_BYTES) {
        sink.emit_record(TelemetryRecord::PickDecision(chunk));
    }
    let got = queue.0.lock().unwrap();
    assert_eq!(got.len(), 1);
    let TelemetryRecord::PickDecision(exported) = &got[0].record else {
        panic!("not a pick.decision");
    };
    assert_eq!(exported.dispatch_result.as_deref(), Some("dispatched"));

    let summary = crate::work_finder::tick_summary(&report, 4, at(), &[], None);
    crate::observability::ops::capture::without_global_sink(|| {
        assert!(!exporting());
        emit_work_finder(&summary, at(), at(), (None, &[], None), &[], "dispatched");
    });
}

/// #12083: a tick the rate-limit breaker skipped whole is a record that names
/// why, with no candidates and nothing observed.
#[test]
fn a_rate_limit_skipped_tick_is_a_named_empty_record() {
    let record = skipped_work_finder_record("host-a", at(), RATE_LIMIT_HELD);
    assert_eq!(record.role, crate::telemetry::kinds::pick_decision::WORK_FINDER_ROLE);
    assert_eq!(record.outcome, "skipped");
    assert_eq!(record.dispatch_result.as_deref(), Some("rate_limit_held"));
    assert!(record.candidates.is_empty() && record.skipped.is_empty());
    assert!(!record.decisions_observed);
}

// ------------------------------------------------------------------------
// #16179: `failure_class` and `queue_unobserved`
// ------------------------------------------------------------------------

fn role_tick(result: RoleTickResult) -> PickTick {
    PickTick {
        role: "champion".to_string(),
        host: "host-a".to_string(),
        tick_id: "t".to_string(),
        started_at: at(),
        ended_at: at(),
        outcome: crate::role_tick_telemetry::result_label(result).to_string(),
    }
}

fn read_of(record: &PickDecisionRecord, path: PickQueuePath) -> &PickQueueRead {
    record
        .queue_unobserved
        .as_ref()
        .and_then(|q| q.paths.iter().find(|p| p.path == path))
        .unwrap_or_else(|| panic!("no {path:?} read on {:?}", record.queue_unobserved))
}

fn failed_reads(serving_queue: Option<&str>, gate: &[(&str, &str)]) -> QueueReadFailures {
    QueueReadFailures {
        serving_queue: serving_queue.map(str::to_string),
        gate: gate
            .iter()
            .map(|(label, error)| ((*label).to_string(), (*error).to_string()))
            .collect(),
    }
}

/// A failed role tick's record carries the class its `role_tick.outcome`
/// carries: the value `failure_class_of` derives for the same inputs. A
/// success tick's record has none, absent on the wire rather than `null`.
#[test]
fn a_failed_role_tick_carries_its_failure_class_and_a_success_tick_carries_none() {
    use crate::observability::lifecycle::RoleFailure;
    use crate::role_runner::RoleTickOutcome;
    let failed = RoleTickOutcome::Failure("free text that must not reach the record".into());
    let site = RoleFailure::new("exited-nonzero", Some(1), "m");
    let class = crate::role_tick_telemetry::failure_class_of(&failed, None, Some(&site), false);
    assert_eq!(class.as_deref(), Some("exited-nonzero"));

    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation::default(),
        "o/r",
        &[],
    )
    .with_failure_class(class.clone());
    assert_eq!(record.failure_class, class);
    assert_eq!(record.outcome, "failure");

    let success = role_record(
        role_tick(RoleTickResult::Success),
        RoleTickResult::Success,
        RoleObservation::default(),
        "o/r",
        &[],
    )
    .with_failure_class(crate::role_tick_telemetry::failure_class_of(
        &RoleTickOutcome::Success,
        None,
        Some(&site),
        false,
    ));
    assert_eq!(success.failure_class, None);
    let json = serde_json::to_value(&success).unwrap();
    assert!(json.get("failure_class").is_none(), "absent, not null: {json}");
    assert!(
        !serde_json::to_string(&record)
            .unwrap()
            .contains("free text"),
        "the failure's free text never reaches the record"
    );

    // An older daemon's role record: no field, read back as `None`.
    let mut old = serde_json::to_value(&record).unwrap();
    old.as_object_mut().unwrap().remove("failure_class");
    let back: PickDecisionRecord = serde_json::from_value(old).unwrap();
    assert_eq!(back.failure_class, None);
    assert_eq!(back.outcome, "failure");
}

/// A tick refused before launch, with no site note, is an explicit
/// `unclassified:pre-launch` on both records — never an absent class.
#[test]
fn a_pre_launch_failure_with_no_site_note_is_the_explicit_fallback() {
    use crate::observability::lifecycle::UNCLASSIFIED_PRE_LAUNCH;
    use crate::role_runner::RoleTickOutcome;
    let failed = RoleTickOutcome::Failure("refused".into());
    let class = crate::role_tick_telemetry::failure_class_of(&failed, None, None, false);
    assert_eq!(class.as_deref(), Some(UNCLASSIFIED_PRE_LAUNCH));
    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation::default(),
        "o/r",
        &[],
    )
    .with_failure_class(class);
    let json = serde_json::to_value(&record).unwrap();
    assert_eq!(json["failure_class"], UNCLASSIFIED_PRE_LAUNCH);
}

/// With no queue observed and nothing tried, every read path is named
/// `not_attempted`, with no error keys on the wire.
#[test]
fn an_unobserved_queue_with_nothing_tried_names_every_path_not_attempted() {
    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation::default(),
        "o/r",
        &[],
    );
    assert_eq!(record.candidate_source, "none");
    let json = serde_json::to_value(&record).unwrap();
    assert_eq!(
        json["queue_unobserved"],
        serde_json::json!({
            "paths": [
                {"path": "serving_queue", "status": "not_attempted"},
                {"path": "listing", "status": "not_attempted"},
                {"path": "gate_listing", "status": "not_attempted"},
            ]
        })
    );
}

/// A failed gate read is named with its closed class and HTTP status; the
/// error text (which names a path) stays in-process.
#[test]
fn a_failed_gate_read_names_the_path_class_and_status() {
    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation {
            failed: failed_reads(
                None,
                &[(
                    "loom:pr",
                    "gh api repos/o/r/issues failed in /home/ubuntu/GitHub/r: gh: Not Found (HTTP 404)",
                )],
            ),
            ..RoleObservation::default()
        },
        "o/r",
        &[],
    );
    let gate = read_of(&record, PickQueuePath::GateListing);
    assert_eq!(gate.status, PickQueueReadStatus::Failed);
    assert_eq!(gate.error_class, Some(PickReadError::NotFound));
    assert_eq!(gate.http_status, Some(404));
    assert_eq!(
        read_of(&record, PickQueuePath::ServingQueue).status,
        PickQueueReadStatus::NotAttempted
    );
    let json = serde_json::to_value(&record).unwrap();
    assert_eq!(
        json["queue_unobserved"]["paths"][2],
        serde_json::json!({
            "path": "gate_listing",
            "status": "failed",
            "error_class": "not_found",
            "http_status": 404,
        })
    );
    assert!(
        !json.to_string().contains("/home/ubuntu"),
        "the raw error text never reaches the record"
    );
}

/// A failed dispatch-time `pr-queue` fetch names `serving_queue` as the path
/// that failed, before the gate's own end.
#[test]
fn a_failed_serving_queue_fetch_names_serving_queue() {
    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation {
            failed: failed_reads(
                Some("gh: API rate limit exceeded for installation ID 1 (HTTP 403)"),
                &[],
            ),
            ..RoleObservation::default()
        },
        "o/r",
        &[],
    );
    let serving = read_of(&record, PickQueuePath::ServingQueue);
    assert_eq!(serving.status, PickQueueReadStatus::Failed);
    assert_eq!(serving.error_class, Some(PickReadError::RateLimited));
    assert_eq!(serving.http_status, Some(403));
    assert_eq!(
        read_of(&record, PickQueuePath::GateListing).status,
        PickQueueReadStatus::NotAttempted
    );
}

/// A gate read that succeeded with no open PR is `empty`, told apart from a
/// read never made; rows from it would have made the source `gate_listing`.
#[test]
fn a_gate_read_with_no_open_pr_is_empty_not_unattempted() {
    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation {
            gate: vec![("loom:pr".to_string(), Vec::new())],
            ..RoleObservation::default()
        },
        "o/r",
        &[],
    );
    assert_eq!(record.candidate_source, "none");
    let gate = read_of(&record, PickQueuePath::GateListing);
    assert_eq!(gate.status, PickQueueReadStatus::Empty);
    assert_eq!((gate.error_class, gate.http_status), (None, None));

    let with_rows = role_record(
        role_tick(RoleTickResult::Success),
        RoleTickResult::Success,
        RoleObservation {
            gate: vec![(
                "loom:pr".to_string(),
                vec![GateRow {
                    number: 7,
                    labels: vec!["loom:pr".to_string()],
                }],
            )],
            ..RoleObservation::default()
        },
        "o/r",
        &[],
    );
    assert_eq!(with_rows.candidate_source, "gate_listing");
    assert_eq!(with_rows.queue_unobserved, None, "only a `none` record carries it");
    let json = serde_json::to_value(&with_rows).unwrap();
    assert!(json.get("queue_unobserved").is_none(), "absent, not null");
}

/// Every chunk repeats both header fields, and an older daemon's record
/// (no `queue_unobserved`) reads back as `None`.
#[test]
fn every_chunk_repeats_the_failure_class_and_queue_unobserved() {
    let rows: Vec<JournalRow> = (1..=300)
        .map(|n| crate::observability::pick_journal::JournalRow {
            number: n,
            stage: "loom:pr".to_string(),
            labels: vec!["loom:blocked".to_string()],
            sort_key: None,
        })
        .collect();
    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation {
            journal: Some(crate::observability::pick_journal::Journal {
                entries: vec![crate::observability::pick_journal::JournalEntry::Queue {
                    at: at(),
                    role: "champion".to_string(),
                    acts_observable: true,
                    total: 300,
                    rows,
                }],
                front_expected: true,
                read: true,
            }),
            ..RoleObservation::default()
        },
        "o/r",
        &["loom:blocked"],
    )
    .with_failure_class(Some("exited-nonzero".to_string()));
    let chunks = split_into_chunks(record.clone(), 4_000);
    assert!(chunks.len() > 1, "the fixture must split");
    let mut held = 0;
    for chunk in &chunks {
        let json = serde_json::to_value(chunk).unwrap();
        assert_eq!(json["failure_class"], "exited-nonzero");
        assert!(json.get("queue_unobserved").is_none(), "a `serving_queue` record");
        let back: PickDecisionRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back.failure_class.as_deref(), Some("exited-nonzero"));
        held += back
            .skipped
            .iter()
            .filter(|s| s.reason == PickSkipReason::OperatorHold)
            .count();
    }
    // The held-queue shape the issue reports: every candidate held, and the
    // tick still a failure whose class the record now names.
    assert_eq!(held, 300);
    assert_eq!(record.candidate_source, "serving_queue");

    let unobserved = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation::default(),
        "o/r",
        &[],
    );
    for chunk in split_into_chunks(unobserved.clone(), CHUNK_BYTES) {
        let json = serde_json::to_value(chunk).unwrap();
        assert_eq!(json["queue_unobserved"]["paths"].as_array().unwrap().len(), 3);
    }
    let mut old = serde_json::to_value(&unobserved).unwrap();
    old.as_object_mut().unwrap().remove("queue_unobserved");
    let back: PickDecisionRecord = serde_json::from_value(old).unwrap();
    assert_eq!(back.queue_unobserved, None);
    assert_eq!(back.candidate_source, "none");
}

/// Through a configured sink, an exported chunk carries both fields.
#[test]
fn the_fields_are_exported_through_a_configured_sink() {
    let record = role_record(
        role_tick(RoleTickResult::Failure),
        RoleTickResult::Failure,
        RoleObservation {
            failed: failed_reads(None, &[("loom:pr", "HTTP 502: Bad Gateway")]),
            ..RoleObservation::default()
        },
        "o/r",
        &[],
    )
    .with_failure_class(Some("exited-nonzero".to_string()));
    let queue = Arc::new(Recording::default());
    let sink = OpsSink::new(queue.clone(), "host-a");
    for chunk in split_into_chunks(record, CHUNK_BYTES) {
        sink.emit_record(TelemetryRecord::PickDecision(chunk));
    }
    let got = queue.0.lock().unwrap();
    assert_eq!(got.len(), 1);
    let TelemetryRecord::PickDecision(exported) = &got[0].record else {
        panic!("not a pick.decision");
    };
    assert_eq!(exported.failure_class.as_deref(), Some("exited-nonzero"));
    let gate = read_of(exported, PickQueuePath::GateListing);
    assert_eq!(
        (gate.status, gate.error_class, gate.http_status),
        (PickQueueReadStatus::Failed, Some(PickReadError::ServerError), Some(502))
    );
}

/// The failure stashes are per root, drained by one tick, and dropped with
/// the rows by [`clear_gate_listings`].
#[test]
fn failure_stashes_are_per_root_and_drain_with_the_rows() {
    clear_gate_listings();
    let a = Path::new("/stash-test/a");
    let b = Path::new("/stash-test/b");
    record_gate_listing_failure(a, "loom:pr", "HTTP 404");
    record_gate_listing_failure(b, "loom:pr", "HTTP 503");
    record_serving_queue_failure("gh: Bad credentials (HTTP 401)");
    assert_eq!(
        take_gate_listing_failures(a),
        vec![("loom:pr".to_string(), "HTTP 404".to_string())]
    );
    assert!(take_gate_listing_failures(a).is_empty(), "drained");
    assert_eq!(take_serving_queue_failure().as_deref(), Some("gh: Bad credentials (HTTP 401)"));
    assert_eq!(take_serving_queue_failure(), None, "drained");

    record_gate_listing_failure(a, "loom:pr", "HTTP 404");
    record_serving_queue_failure("HTTP 404");
    clear_gate_listings();
    assert!(take_gate_listing_failures(a).is_empty());
    assert_eq!(take_serving_queue_failure(), None);
}

/// The closed error classes, from `gh`'s own diagnostics and the reader's
/// messages; the fallback is an explicit `other`, never an absent class.
#[test]
fn read_errors_classify_from_the_gh_diagnostic() {
    use PickReadError as E;
    let cases = [
        (
            "gh: API rate limit exceeded for installation ID 1 (HTTP 403)",
            E::RateLimited,
            Some(403),
        ),
        ("gh: API rate limit exceeded (HTTP 429)", E::RateLimited, Some(429)),
        (
            "gh: You have exceeded a secondary rate limit. (HTTP 403)",
            E::RateLimited,
            Some(403),
        ),
        ("gh: Bad credentials (HTTP 401)", E::Auth, Some(401)),
        ("gh: Requires authentication (HTTP 401)", E::Auth, Some(401)),
        ("gh: Resource not accessible by integration (HTTP 403)", E::Forbidden, Some(403)),
        ("gh: Not Found (HTTP 404)", E::NotFound, Some(404)),
        ("gh: Service Unavailable (HTTP 503)", E::ServerError, Some(503)),
        ("gh: Internal Server Error (HTTP 500)", E::ServerError, Some(500)),
        (
            "error sending request for url (https://api.github.com/): connection reset by peer",
            E::Transport,
            None,
        ),
        ("gh: executable not found on PATH", E::Transport, None),
        (
            "forge_listing: parse REST issues JSON from /repos/o/r/issues: expected value",
            E::Parse,
            None,
        ),
        ("PR listing must be an array", E::Parse, None),
        (
            "forge_listing: 304 for /repos/o/r/issues but the cache entry vanished; will re-fetch",
            E::Other,
            None,
        ),
        ("no trigger probe configured", E::Other, None),
    ];
    for (text, class, status) in cases {
        assert_eq!(PickReadError::classify(text), class, "{text}");
        assert_eq!(crate::writer_limit::parse_http_status(text), status, "{text}");
        assert_ne!(PickReadError::classify(text).as_str(), "");
    }
    // Wire names are the snake_case a query filters on.
    assert_eq!(serde_json::to_value(E::RateLimited).unwrap(), "rate_limited");
}
