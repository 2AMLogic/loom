//! Coverage for the closed hold-cause vocabulary (Issue #9017) and the
//! tick-level hold it names (#11857). Its own file, independent of the shared
//! `work_finder/tests.rs` harness.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use super::super::{ready_queue, PriorityCandidate, TickReport};
use super::{causes_per_root, HaltCause};
use crate::main_health_gate::WorkspaceHealthStates;
use crate::observability::ops::dispatch::tick_result;
use crate::types::QueueDisposition;

// ---- vocabulary -----------------------------------------------------------

/// The wire tokens are pinned verbatim: a `workspace_halted` row's `detail`
/// is one of these strings, exactly, and public views rely on the closed
/// vocabulary (Issue #9017 AC).
#[test]
fn cause_tokens_are_pinned() {
    assert_eq!(HaltCause::MainRed.as_str(), "main_red");
    assert_eq!(HaltCause::GatePending.as_str(), "gate_pending");
    assert_eq!(HaltCause::TokenPool.as_str(), "token_pool");
    assert_eq!(HaltCause::PreflightAdvisory.as_str(), "preflight_advisory");
    assert_eq!(HaltCause::Drain.as_str(), "drain");
}

// ---- per-root fold --------------------------------------------------------

fn states_with(root: &str, halted: bool, gate: bool) -> WorkspaceHealthStates {
    let states = WorkspaceHealthStates::new();
    let root = PathBuf::from(root);
    let s = states.get_or_create(&root);
    s.set_halted(halted);
    s.set_gate_in_flight(gate);
    states
}

fn roots2() -> Vec<PathBuf> {
    vec![PathBuf::from("/tmp/repo-a"), PathBuf::from("/tmp/repo-b")]
}

/// A clean root with no holds anywhere is `None` (not held), and each cause
/// source maps to its own token (Issue #9017 AC, one value per source).
#[test]
fn each_hold_source_names_its_own_cause() {
    // main_red: root A verified-red.
    let states = states_with("/tmp/repo-a", true, false);
    let got = causes_per_root(&states, &roots2(), false, &[None, None], false);
    assert_eq!(got, vec![Some(HaltCause::MainRed), None]);

    // gate_pending: root A gate in flight, suppressor on.
    let states = states_with("/tmp/repo-a", false, true);
    let got = causes_per_root(&states, &roots2(), true, &[None, None], false);
    assert_eq!(got, vec![Some(HaltCause::GatePending), None]);

    // gate in flight but suppressor OFF ⇒ not held (byte-for-byte the bool
    // fold's pre-#4084 behaviour).
    let got = causes_per_root(&states, &roots2(), false, &[None, None], false);
    assert_eq!(got, vec![None, None]);

    // token_pool / preflight_advisory arrive via the preflight cause slice.
    let states = states_with("/tmp/repo-a", false, false);
    let got = causes_per_root(
        &states,
        &roots2(),
        false,
        &[
            Some(HaltCause::TokenPool),
            Some(HaltCause::PreflightAdvisory),
        ],
        false,
    );
    assert_eq!(
        got,
        vec![
            Some(HaltCause::TokenPool),
            Some(HaltCause::PreflightAdvisory)
        ]
    );

    // A preflight slice shorter than roots defaults to not held, mirroring
    // the bool fold's `unwrap_or(false)`.
    let got = causes_per_root(&states, &roots2(), false, &[Some(HaltCause::TokenPool)], false);
    assert_eq!(got, vec![Some(HaltCause::TokenPool), None]);

    // drain is daemon-global: it names every root.
    let got = causes_per_root(&states, &roots2(), false, &[None, None], true);
    assert_eq!(got, vec![Some(HaltCause::Drain), Some(HaltCause::Drain)]);
}

// ---- the cause is safe on public views -------------------------------------

/// The cause is safe on public views: `exportable_detail` passes a
/// `workspace_halted` row's detail through (closed vocabulary, #9017).
#[test]
fn exportable_detail_passes_the_cause_through() {
    use crate::telemetry::queue_repo::exportable_detail;
    assert_eq!(
        exportable_detail(QueueDisposition::WorkspaceHalted, Some("token_pool")),
        Some("token_pool".to_string())
    );
    assert_eq!(exportable_detail(QueueDisposition::WorkspaceHalted, None), None);
    // Free-form dispositions stay redacted.
    assert_eq!(exportable_detail(QueueDisposition::DispatchError, Some("boom")), None);
}

// ---- a partial hold does not name the tick (#11857) ------------------------

/// The report the step tick hands [`TickReport::note_halts`]: one queue row
/// per listed item per root, a held root's rows `WorkspaceHalted` and every
/// other row resolved as `open`.
fn held_report(backlogs: &[&[u32]], held: &[bool], open: QueueDisposition) -> TickReport {
    let mut report = TickReport::default();
    for (idx, backlog) in backlogs.iter().enumerate() {
        for &n in *backlog {
            let is_held = held.get(idx).copied().unwrap_or(false);
            report.queue.push(ready_queue::TickQueueRow {
                key: PriorityCandidate {
                    workspace_idx: idx,
                    number: n,
                    ..PriorityCandidate::default()
                },
                disposition: Some(if is_held {
                    QueueDisposition::WorkspaceHalted
                } else {
                    open
                }),
                detail: None,
                updated_at: None,
                held_until: None,
                story_points: None,
                step: None,
            });
        }
    }
    let causes: Vec<Option<HaltCause>> = held
        .iter()
        .map(|&h| h.then_some(HaltCause::MaintainOnly))
        .collect();
    report.note_halts(held, Some(&causes), held.len());
    report
}

/// **#11857 acceptance.** One maintain-only root beside healthy roots that
/// have nothing dispatchable: the hold does not cover the tick's work, so the
/// tick result is its per-candidate result, not `halted_maintain_only`. The
/// cause and the held count stay on the report for the span.
#[test]
fn one_held_root_beside_healthy_idle_roots_does_not_name_the_tick() {
    // The healthy roots' candidates are all skipped (parked), so nothing was
    // dispatchable there: that, not the hold, is why nothing started.
    let report =
        held_report(&[&[1, 2], &[3], &[4]], &[true, false, false], QueueDisposition::Parked);
    assert!(report.halted, "the hold is still recorded");
    assert!(report.halt_partial);
    assert_eq!(report.halt_causes, vec![HaltCause::MaintainOnly]);
    assert_eq!(report.held_roots, 1);

    // Nothing ready anywhere, one root of three held: an idle tick.
    let report = held_report(&[&[], &[], &[]], &[true, false, false], QueueDisposition::Parked);
    assert_eq!((report.held_roots, report.halt_partial), (1, true));
    assert!(!report.halted_fully(), "a partial hold leaves tick-level reactions on");
}

/// #11857: the hold names the tick when it covers the work — every root with
/// candidates held (a healthy empty root does not dilute it), or every root
/// held when none has any.
#[test]
fn a_hold_covering_every_root_with_work_names_the_tick() {
    let report = held_report(&[&[1], &[2]], &[true, true], QueueDisposition::Dispatched);
    assert_eq!((report.held_roots, report.halt_partial), (2, false));
    assert!(report.halted_fully());
    assert_eq!(tick_result(&report), "halted_maintain_only");

    // The held root is the only one with work: the hold explains the tick.
    let report = held_report(&[&[1], &[]], &[true, false], QueueDisposition::Dispatched);
    assert_eq!((report.held_roots, report.halt_partial), (1, false));
    assert_eq!(tick_result(&report), "halted_maintain_only");

    // Nothing ready anywhere and every root held.
    let report = held_report(&[&[], &[]], &[true, true], QueueDisposition::Dispatched);
    assert_eq!((report.held_roots, report.halt_partial), (2, false));

    // No hold at all: nothing counted, nothing partial.
    let report = held_report(&[&[], &[]], &[false, false], QueueDisposition::Dispatched);
    assert_eq!((report.halted, report.held_roots, report.halt_partial), (false, 0, false));
    assert_eq!(tick_result(&report), "no_eligible_work");
}

#[test]
fn the_disk_floor_holds_every_root_over_any_other_cause() {
    let causes = vec![None, Some(HaltCause::MainRed), Some(HaltCause::Drain)];
    assert_eq!(super::apply_disk_floor(causes.clone(), false), causes);
    assert_eq!(super::apply_disk_floor(causes, true), [Some(HaltCause::DiskFloor); 3]);
    assert_eq!(HaltCause::from_wire("disk_floor"), Some(HaltCause::DiskFloor));
    assert_eq!(
        crate::observability::ops::dispatch::halted_result(&[HaltCause::DiskFloor]),
        "halted_disk_floor"
    );
}
