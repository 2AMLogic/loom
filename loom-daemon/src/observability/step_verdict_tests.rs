//! `step_verdict` (#12027): one test per projection row, the refusal store's
//! identity rules, the ledger's record-only view, and the no-effect guards.

use chrono::{Duration, TimeZone};

use super::*;
use crate::observability::pick_journal::JournalRow;

const REPO: &str = "acme/app";

fn t(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 15, 3, minute, 0).unwrap()
}

fn ctx(now: DateTime<Utc>) -> Context<'static> {
    Context {
        role: "champion",
        repo: REPO,
        host: "host-a",
        now,
    }
}

fn marker(minute: u32, number: u32, is_pr: bool, text: &str, head: Option<&str>) -> JournalEntry {
    JournalEntry::Marker {
        at: t(minute),
        number,
        is_pr,
        marker: text.to_string(),
        head_sha: head.map(str::to_string),
    }
}

fn act(minute: u32, number: u32, action: &str) -> JournalEntry {
    JournalEntry::Act {
        at: t(minute),
        number,
        action: action.to_string(),
    }
}

fn applied(minute: u32, number: u32, action: &str, by: &str) -> JournalEntry {
    JournalEntry::Applied {
        at: t(minute),
        number,
        is_pr: false,
        action: action.to_string(),
        by: by.to_string(),
        head_sha: None,
    }
}

/// A PR write a daemon subcommand journaled with the head it named.
fn applied_at_head(minute: u32, number: u32, action: &str, by: &str, head: &str) -> JournalEntry {
    JournalEntry::Applied {
        at: t(minute),
        number,
        is_pr: true,
        action: action.to_string(),
        by: by.to_string(),
        head_sha: Some(head.to_string()),
    }
}

fn journal(entries: Vec<JournalEntry>) -> Journal {
    Journal {
        entries,
        front_expected: true,
        read: true,
    }
}

fn step(role: StepRole, item: u32, outcome: Option<&str>) -> Source {
    let mode = if role.acts_on_pr() { "pr" } else { "issue" };
    let id = format!("step-{}-{item}-1", role.as_str());
    let mut text = format!("==== loom-daemon dispatch: t sweep_id={id} item={item} ====\n");
    if let Some(outcome) = outcome {
        text.push_str(&format!("CHAMPION-STEP mode={mode} item={item} outcome={outcome}\n"));
    }
    Source::Step(StepSource {
        sweep_id: id,
        step: role,
        item,
        end: StepEnd::Exited(Some(0)),
        log_text: Some(text),
        hold_auth_before: None,
    })
}

fn one(
    source: &Source,
    journal: Option<&Journal>,
    store: &mut RefusalStore,
    now: DateTime<Utc>,
) -> PassVerdictRecord {
    let mut records = records_for(&ctx(now), source, journal, store);
    assert_eq!(records.len(), 1, "{records:?}");
    records.remove(0)
}

fn class_reason(r: &PassVerdictRecord) -> (&str, &str) {
    (r.step.class.as_deref().unwrap(), r.reason.as_deref().unwrap())
}

const CI_MARKER: &str = "<!-- champion:reject:ci-status:Lint,Rust Unit Tests -->";

/// (a) The #11277 shape: `outcome=rejected` with a `ci-status` marker, PR
/// still `loom:pr`. The projection says why; the ledger's own view (an
/// unchanged item with a verdict line) is `failed unclassified`, shown, not
/// remapped.
#[test]
fn a_red_ci_rejection_is_refused_ci_failing_and_the_ledger_disagrees_visibly() {
    let mut store = RefusalStore::default();
    let j = journal(vec![marker(1, 11277, true, CI_MARKER, Some("abc1234"))]);
    let r = one(
        &step(StepRole::ChampionMerge, 11277, Some("rejected")),
        Some(&j),
        &mut store,
        t(5),
    );
    assert_eq!(class_reason(&r), ("refused", "ci_failing"));
    assert_eq!(r.verdict, "refused", "verdict mirrors class for passVerdictQuery");
    assert_eq!(r.mechanism, "step:champion");
    assert_eq!(r.artifact, "pr");
    assert_eq!(r.step.step.as_deref(), Some("champion_pr"));
    assert_eq!(r.step.reason_set.as_deref(), Some(champion::MERGE_REASON_SET));
    assert_eq!(r.step.ledger_class.as_deref(), Some("failed"));
    assert_eq!(r.step.ledger_reason.as_deref(), Some("unclassified"));
    assert_eq!(r.step.criterion_key.as_deref(), Some("ci-status"));
    assert_eq!(r.step.reason_key.as_deref(), Some("Lint,Rust Unit Tests"));
    assert_eq!(r.step.head_sha.as_deref(), Some("abc1234"));
    assert_eq!(r.step.first_refused_at, Some(t(5)));
    assert_eq!(r.step.evaluated_at, Some(t(5)));
    assert!(r.step.loom.is_some());
    assert!(r.applied);
}

/// (b) The next tick's guard posts nothing: the step still says
/// `rejected`, and the standing identity names it, unchanged.
#[test]
fn a_duplicate_suppressed_rejection_keeps_the_identity_and_first_refused_at() {
    let mut store = RefusalStore::default();
    let j = journal(vec![marker(1, 9, true, CI_MARKER, Some("abc1234"))]);
    let first =
        one(&step(StepRole::ChampionMerge, 9, Some("rejected")), Some(&j), &mut store, t(5));
    let again = one(
        &step(StepRole::ChampionMerge, 9, Some("rejected")),
        Some(&journal(vec![])),
        &mut store,
        t(20),
    );
    assert_eq!(class_reason(&again), ("refused", "ci_failing"));
    assert_eq!(again.step.first_refused_at, first.step.first_refused_at);
    assert_eq!(again.step.criterion_key, first.step.criterion_key);
    assert_eq!(again.step.reason_key, first.step.reason_key);
    assert_eq!(again.step.head_sha, first.step.head_sha);
    assert_eq!(again.step.fact_id, first.step.fact_id, "same inputs, same hour");
    assert!(!again.applied, "nothing was written this run");
}

/// (c) A new failing check set is a new identity.
#[test]
fn a_new_failing_check_set_restarts_first_refused_at() {
    let mut store = RefusalStore::default();
    let j1 = journal(vec![marker(1, 9, true, CI_MARKER, Some("abc1234"))]);
    one(&step(StepRole::ChampionMerge, 9, Some("rejected")), Some(&j1), &mut store, t(5));
    let other = "<!-- champion:reject:ci-status:Lint -->";
    let j2 = journal(vec![marker(30, 9, true, other, Some("abc1234"))]);
    let r = one(
        &step(StepRole::ChampionMerge, 9, Some("rejected")),
        Some(&j2),
        &mut store,
        t(31),
    );
    assert_eq!(r.step.first_refused_at, Some(t(31)));
    assert_eq!(r.step.reason_key.as_deref(), Some("Lint"));
}

/// (d) A merge is `verdict merged` and clears the standing refusal.
#[test]
fn a_merge_act_is_verdict_merged_and_clears_the_store() {
    let mut store = RefusalStore::default();
    let j1 = journal(vec![marker(1, 9, true, CI_MARKER, None)]);
    one(&step(StepRole::ChampionMerge, 9, Some("rejected")), Some(&j1), &mut store, t(5));
    let j2 = journal(vec![act(40, 9, "merged")]);
    let r = one(&step(StepRole::ChampionMerge, 9, Some("merged")), Some(&j2), &mut store, t(41));
    assert_eq!(class_reason(&r), ("verdict", "merged"));
    assert_eq!(r.step.ledger_class.as_deref(), Some("verdict"), "moved by the merge");
    assert!(store.entries.get(REPO).is_none_or(BTreeMap::is_empty));
    // The step-path fallback when the front is opted out: the line alone.
    let r = one(
        &step(StepRole::ChampionMerge, 10, Some("merged")),
        Some(&journal(vec![])),
        &mut store,
        t(42),
    );
    assert_eq!(class_reason(&r), ("verdict", "merged"));
}

/// (e) No readable journal: the ledger's probe failed, the projection is
/// still emitted from the step's line.
#[test]
fn an_unread_journal_is_probe_failed_and_the_projection_still_emits() {
    let mut store = RefusalStore::default();
    let r = one(&step(StepRole::ChampionMerge, 9, Some("failed")), None, &mut store, t(5));
    assert_eq!(class_reason(&r), ("failed", "failed"));
    assert_eq!(r.step.ledger_class.as_deref(), Some("failed"));
    assert_eq!(r.step.ledger_reason.as_deref(), Some("probe_failed"));
    let unread = Journal {
        read: false,
        ..journal(vec![])
    };
    let r = one(&step(StepRole::ChampionMerge, 9, Some("held")), Some(&unread), &mut store, t(5));
    assert_eq!(r.step.ledger_reason.as_deref(), Some("probe_failed"));
}

/// (f) `fact_id` is derived: two calls, two hosts, same inputs, one id.
#[test]
fn fact_id_is_deterministic_across_calls_and_hosts() {
    let j = journal(vec![marker(1, 9, true, CI_MARKER, Some("abc1234"))]);
    let source = step(StepRole::ChampionMerge, 9, Some("rejected"));
    let a = one(&source, Some(&j), &mut RefusalStore::default(), t(5));
    let b = records_for(
        &Context {
            host: "host-b",
            ..ctx(t(5))
        },
        &source,
        Some(&j),
        &mut RefusalStore::default(),
    )
    .remove(0);
    assert!(a.step.fact_id.is_some());
    assert_eq!(a.step.fact_id, b.step.fact_id);
    assert_eq!(a.pass_id, b.pass_id, "a step's pass id is its sweep id's");
}

#[test]
fn every_merge_marker_row_projects_its_reason() {
    for (text, reason) in [
        ("<!-- champion:reject:merge-conflict:merge-conflict -->", "conflict"),
        ("<!-- champion:reject:label-check:loom:pr -->", "label"),
        ("<!-- champion:reject:size-check:size-check -->", "size"),
        ("<!-- champion:reject:recency-check:x -->", "unknown"),
        ("<!-- champion:critical-file-hold -->", "critical_file"),
        ("<!-- champion:stale-pr-notice:2026-10-01 -->", "stale"),
    ] {
        let j = journal(vec![marker(1, 9, true, text, None)]);
        let r = one(
            &step(StepRole::ChampionMerge, 9, Some("rejected")),
            Some(&j),
            &mut RefusalStore::default(),
            t(5),
        );
        assert_eq!(class_reason(&r), ("refused", reason), "{text}");
        assert!(champion::MERGE_REASONS.contains(&reason));
    }
    assert_eq!(
        champion::merge_marker("<!-- champion:reject:label-check:loom:pr,loom:blocked -->")
            .map(|(_, key, _)| key),
        Some("loom:pr,loom:blocked".to_string()),
        "a reason key keeps its own colons"
    );
    assert!(champion::merge_marker("<!-- champion:critical-file-hold-cleared -->").is_none());
    assert!(champion::merge_marker("<!-- champion:merge-risk-hold -->").is_none());
}

#[test]
fn every_merge_outcome_row_projects_its_reason() {
    for (outcome, class, reason) in [
        (Some("requeued"), "noop", "unspecified"),
        (Some("skipped"), "noop", "unspecified"),
        (Some("held"), "noop", "held"),
        (Some("head-moved"), "refused", "head_moved"),
        (Some("not-eligible"), "refused", "not_eligible"),
        (Some("failed"), "failed", "failed"),
        (Some("rejected"), "refused", "unknown"),
        (None, "failed", "unclassified"),
    ] {
        let r = one(
            &step(StepRole::ChampionMerge, 9, outcome),
            Some(&journal(vec![])),
            &mut RefusalStore::default(),
            t(5),
        );
        assert_eq!(class_reason(&r), (class, reason), "{outcome:?}");
    }
}

#[test]
fn a_moved_head_clears_the_standing_refusal() {
    let mut store = RefusalStore::default();
    let j = journal(vec![marker(1, 9, true, CI_MARKER, Some("abc1234"))]);
    one(&step(StepRole::ChampionMerge, 9, Some("rejected")), Some(&j), &mut store, t(5));
    one(
        &step(StepRole::ChampionMerge, 9, Some("head-moved")),
        Some(&journal(vec![])),
        &mut store,
        t(9),
    );
    let r = one(
        &step(StepRole::ChampionMerge, 9, Some("rejected")),
        Some(&journal(vec![])),
        &mut store,
        t(12),
    );
    assert_eq!(class_reason(&r), ("refused", "unknown"));
    assert_eq!(r.step.first_refused_at, None);
}

/// #14639: a step a guard refused mid-flight can end with its lease
/// released (`outcome=skipped reason=guard_refused`) and no
/// `CHAMPION-STEP` line in its log. The daemon's own journaled release is
/// the fallback, so the typed run keeps the reason instead of projecting
/// `unclassified` — the two 0.19.1316 receipts (sky130-comparator #347,
/// loom-ui #6934).
#[test]
fn a_released_leases_typed_outcome_backs_a_missing_step_line() {
    let released = |number: u32, outcome: &str, reason: Option<&str>| JournalEntry::Released {
        at: t(3),
        number,
        outcome: outcome.to_string(),
        reason: reason.map(str::to_string),
    };
    let mut store = RefusalStore::default();
    let j = journal(vec![released(9, "skipped", Some("guard_refused"))]);
    let r = one(&step(StepRole::ChampionMerge, 9, None), Some(&j), &mut store, t(5));
    assert_eq!(class_reason(&r), ("noop", "guard_refused"));
    assert_eq!(r.detail.as_deref(), Some("guard_refused"));
    assert_eq!(r.step.sweep_id.as_deref(), Some("step-champion_merge-9-1"));
    assert_ne!(r.step.ledger_class.as_deref(), Some("failed"));
    // The reason is a closed token, not an echo of anything else.
    assert!(champion::MERGE_REASONS.contains(&"guard_refused"));
    // Another item's release never speaks for this one.
    let j = journal(vec![released(8, "skipped", Some("guard_refused"))]);
    let r = one(&step(StepRole::ChampionMerge, 9, None), Some(&j), &mut store, t(5));
    assert_eq!(class_reason(&r), ("failed", "unclassified"));
}

/// The recognized step line keeps precedence (#14639): a release recording a
/// different outcome never overrides what the step itself said.
#[test]
fn a_real_step_line_wins_over_the_released_lease() {
    let j = journal(vec![JournalEntry::Released {
        at: t(3),
        number: 9,
        outcome: "skipped".to_string(),
        reason: Some("guard_refused".to_string()),
    }]);
    for (prior, fields, expected, detail) in [
        (
            None,
            "outcome=requeued reason=pin_missing",
            ("noop", "pin_missing"),
            Some("pin_missing"),
        ),
        (None, "outcome=requeued", ("noop", "unspecified"), None),
        (
            Some("skipped reason=ci_pending"),
            "outcome=requeued",
            ("noop", "unspecified"),
            None,
        ),
        (None, "outcome=skipped reason=bogus", ("noop", "unspecified"), Some("bogus")),
        (None, "reason=ci_pending", ("failed", "unclassified"), Some("missing_outcome")),
    ] {
        let Source::Step(mut s) = step(StepRole::ChampionMerge, 9, prior) else {
            unreachable!()
        };
        s.log_text
            .as_mut()
            .unwrap()
            .push_str(&format!("CHAMPION-STEP mode=pr item=9 {fields}\n"));
        let r = one(&Source::Step(s), Some(&j), &mut RefusalStore::default(), t(5));
        assert_eq!(class_reason(&r), expected, "{fields}");
        assert_eq!(r.detail.as_deref(), detail);
    }
}

/// A release that recorded no usable outcome (`none`, or a word the reason
/// set does not know) leaves the projection as it was (#14639); an unknown
/// `reason=` token still stops at `unspecified`, like the log line's own.
#[test]
fn a_release_without_a_usable_outcome_stays_unclassified() {
    for outcome in ["none", "bogus"] {
        let j = journal(vec![JournalEntry::Released {
            at: t(3),
            number: 9,
            outcome: outcome.to_string(),
            reason: Some("guard_refused".to_string()),
        }]);
        let r = one(
            &step(StepRole::ChampionMerge, 9, None),
            Some(&j),
            &mut RefusalStore::default(),
            t(5),
        );
        assert_eq!(class_reason(&r), ("failed", "unclassified"), "{outcome}");
        let expected = format!("unknown_outcome:{outcome}");
        assert_eq!(r.detail.as_deref(), Some(expected.as_str()), "{outcome}");
    }
    let j = journal(vec![JournalEntry::Released {
        at: t(3),
        number: 9,
        outcome: "skipped".to_string(),
        reason: Some("bogus".to_string()),
    }]);
    let r = one(
        &step(StepRole::ChampionMerge, 9, None),
        Some(&j),
        &mut RefusalStore::default(),
        t(5),
    );
    assert_eq!(class_reason(&r), ("noop", "unspecified"));
}

/// #17195: the merge gate's catch-all says why it was reached, in the
/// record's `detail` — the reason stays `unclassified`, the verdict `failed`
/// and the reason set unchanged. No `CHAMPION-STEP` line for the item and
/// no released lease naming an outcome is `no_step_line`; a line that
/// carries no `outcome=` is `missing_outcome`; a word no row matches is
/// `unknown_outcome:<word>`, the word in token characters only.
#[test]
fn an_unclassified_merge_step_names_why_in_its_detail() {
    let unclassified = |line: Option<&str>| {
        let Source::Step(mut s) = step(StepRole::ChampionMerge, 9, None) else {
            unreachable!()
        };
        if let Some(line) = line {
            s.log_text
                .as_mut()
                .unwrap()
                .push_str(&format!("CHAMPION-STEP mode=pr item=9 {line}\n"));
        }
        one(&Source::Step(s), Some(&journal(vec![])), &mut RefusalStore::default(), t(5))
    };
    for (line, detail) in [
        (None, "no_step_line"),
        (Some("reason=ci_pending"), "missing_outcome"),
        (Some("outcome="), "missing_outcome"),
        (Some("outcome=bogus"), "unknown_outcome:bogus"),
        (Some("outcome=Merged"), "unknown_outcome:Merged"),
        (Some("outcome=re-queued"), "unknown_outcome:re-queued"),
        (Some("outcome=crash!"), "unknown_outcome:crash"),
    ] {
        let r = unclassified(line);
        assert_eq!(class_reason(&r), ("failed", "unclassified"), "{line:?}");
        assert_eq!(r.verdict, "failed", "{line:?}");
        assert_eq!(r.detail.as_deref(), Some(detail), "{line:?}");
        assert_eq!(r.step.reason_set.as_deref(), Some(champion::MERGE_REASON_SET), "{line:?}");
    }
}

/// #9548, #14639: a release marker read off the forge is untrusted prose.
/// Only the daemon's own journaled release (`JournalEntry::Released`) is
/// fallback evidence — a posted marker comment, however it is shaped,
/// never supplies the outcome or the reason.
#[test]
fn an_untrusted_release_marker_comment_never_supplies_the_reason() {
    for body in [
        "<!-- loom:pr-lease-released role=champion host=h sweep=s step=champion_merge outcome=skipped reason=guard_refused -->",
        "<!-- champion:released outcome=skipped reason=guard_refused -->",
    ] {
        let j = journal(vec![marker(3, 9, true, body, None)]);
        let r =
            one(&step(StepRole::ChampionMerge, 9, None), Some(&j), &mut RefusalStore::default(), t(5));
        assert_eq!(class_reason(&r), ("failed", "unclassified"), "{body}");
    }
}

/// A role tick has no step log to lose; its records stay write-driven, so a
/// release alone projects nothing (#14639).
#[test]
fn a_tick_release_alone_projects_nothing() {
    let j = journal(vec![JournalEntry::Released {
        at: t(3),
        number: 9,
        outcome: "skipped".to_string(),
        reason: Some("guard_refused".to_string()),
    }]);
    let records = records_for(
        &ctx(t(9)),
        &Source::Tick { started_at: t(0) },
        Some(&j),
        &mut RefusalStore::default(),
    );
    assert!(records.is_empty());
}

#[test]
fn every_promotion_row_projects_its_reason() {
    let issue = |entries: Vec<JournalEntry>, outcome: Option<&str>| {
        one(
            &step(StepRole::ChampionPromote, 42, outcome),
            Some(&journal(entries)),
            &mut RefusalStore::default(),
            t(5),
        )
    };
    let r = issue(vec![act(1, 42, "promoted")], Some("promoted"));
    assert_eq!(class_reason(&r), ("verdict", "promoted"));
    assert_eq!(r.artifact, "issue");
    assert_eq!(r.step.step.as_deref(), Some("champion_issue"));
    assert_eq!(r.step.reason_set.as_deref(), Some(champion::PROMOTION_REASON_SET));

    let revise = vec![
        marker(1, 42, false, "<!-- champion:proposal-verdict:body-0123abcd -->", None),
        marker(1, 42, false, "<!-- champion:revise:body-0123abcd -->", None),
    ];
    let r = issue(revise, Some("revise"));
    assert_eq!(class_reason(&r), ("refused", "not_obviously_beneficial"));
    assert_eq!(r.step.body_hash.as_deref(), Some("0123abcd"));

    let escalate = vec![
        applied(1, 42, "escalated", "operator_decision"),
        marker(2, 42, false, "<!-- champion:proposal-escalated -->", None),
    ];
    assert_eq!(class_reason(&issue(escalate, Some("operator"))), ("refused", "needs_operator"));

    let close = vec![marker(
        1,
        42,
        false,
        "<!-- champion:premise-false-closed:deadbeef -->",
        None,
    )];
    assert_eq!(class_reason(&issue(close, Some("closed"))), ("refused", "premise_false"));

    let park = vec![applied(1, 42, "blocked", "park_record")];
    assert_eq!(class_reason(&issue(park, Some("blocked"))), ("refused", "blocked_dependency"));

    let evaluating = vec![JournalEntry::Listing {
        at: t(0),
        rows: vec![JournalRow {
            number: 42,
            stage: "loom:curated".into(),
            labels: vec!["loom:curated".into(), "loom:evaluating".into()],
            sort_key: None,
        }],
    }];
    let r = issue(evaluating, Some("not-eligible"));
    assert_eq!(class_reason(&r), ("noop", "evaluating_claimed"));
    assert_eq!(r.step.proposal_label.as_deref(), Some("loom:curated"));
    assert_eq!(r.step.pre_labels.len(), 2);

    assert_eq!(class_reason(&issue(vec![], Some("not-eligible"))), ("noop", "not_eligible"));
    assert_eq!(class_reason(&issue(vec![], Some("failed"))), ("failed", "failed"));
    assert_eq!(class_reason(&issue(vec![], None)), ("failed", "unclassified"));
    for reason in ["promoted", "needs_operator", "evaluating_claimed"] {
        assert!(champion::PROMOTION_REASONS.contains(&reason));
    }
}

/// A role-runner tick: one record per item with a projected write, none
/// for anything else (a claim, an unrelated marker).
#[test]
fn a_role_tick_emits_one_record_per_item_with_a_projected_write() {
    let mut store = RefusalStore::default();
    let j = journal(vec![
        marker(1, 5, true, CI_MARKER, None),
        act(2, 6, "merged"),
        act(3, 7, "claimed"),
        marker(4, 8, false, "<!-- champion:dep-defer:abc -->", None),
        act(5, 42, "promoted"),
    ]);
    let records = records_for(&ctx(t(9)), &Source::Tick { started_at: t(0) }, Some(&j), &mut store);
    let got: Vec<(u64, &str, &str)> = records
        .iter()
        .map(|r| (r.number, r.verdict.as_str(), r.reason.as_deref().unwrap()))
        .collect();
    assert_eq!(
        got,
        vec![
            (5, "refused", "ci_failing"),
            (6, "verdict", "merged"),
            (42, "verdict", "promoted")
        ]
    );
    assert_eq!(records[0].at, t(1), "stamped at the write, not the drain");
    assert_eq!(records[0].step.first_refused_at, Some(t(1)));
    assert!(records.iter().all(|r| r.step.ledger_class.is_none()), "no step, no ledger line");
    assert_eq!(records[0].pass_id, records[1].pass_id);
}

#[test]
fn a_role_with_no_projection_emits_nothing() {
    let j = journal(vec![marker(1, 5, true, CI_MARKER, None)]);
    let ctx = Context {
        role: "judge",
        ..ctx(t(5))
    };
    let source = Source::Tick { started_at: t(0) };
    assert!(records_for(&ctx, &source, Some(&j), &mut RefusalStore::default()).is_empty());
}

/// A `--pr` step on an unlabelled PR is a triage (#12499): its three
/// outcomes project onto their own reason set, never the merge gate's
/// `failed unclassified`.
#[test]
fn a_pr_triage_projects_onto_the_triage_reason_set() {
    for (word, class, reason) in [
        ("triaged", "verdict", "review_requested"),
        ("triage-blocked", "refused", "blocked"),
        ("triage-operator", "refused", "operator"),
    ] {
        let r = one(
            &step(StepRole::ChampionMerge, 12, Some(word)),
            Some(&journal(vec![])),
            &mut RefusalStore::default(),
            t(5),
        );
        assert_eq!(class_reason(&r), (class, reason), "{word}");
        assert_eq!(r.step.reason_set.as_deref(), Some(champion::TRIAGE_REASON_SET));
        assert_eq!(r.step.step.as_deref(), Some("champion_pr"));
        assert!(champion::TRIAGE_REASONS.contains(&reason));
    }
}

#[test]
fn the_staged_step_reads_only_its_own_log_section() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    std::fs::write(
        &log,
        "==== loom-daemon dispatch: t sweep_id=step-champion_merge-9-1 item=9 ====\n\
         CHAMPION-STEP mode=pr item=9 outcome=merged\n\
         ==== loom-daemon dispatch: t sweep_id=step-champion_merge-9-2 item=9 ====\n\
         CHAMPION-STEP mode=pr item=9 outcome=requeued\n",
    )
    .unwrap();
    let staged = StagedStep {
        sweep_id: "step-champion_merge-9-2".into(),
        step: StepRole::ChampionMerge,
        item: 9,
        end: StepEnd::Exited(Some(0)),
        log,
        hold_auth_before: None,
    };
    stage_step(staged.clone());
    assert_eq!(take_staged_step(), Some(staged.clone()));
    assert_eq!(take_staged_step(), None, "taken once");
    let source = staged.read();
    let text = source.log_text.unwrap();
    assert!(text.contains("outcome=requeued") && !text.contains("outcome=merged"));
}

/// #14874: the staged read is bounded by the next dispatch header, and the
/// UTF-8-safe tail bound applies to the requested section alone: a later
/// dispatch's bulk cannot push the section's own outcome out of the window,
/// and a multibyte character at the cutoff cannot panic the boundary walk.
#[test]
fn the_detached_tail_bound_applies_to_the_requested_section() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let header =
        |id: &str| format!("==== loom-daemon dispatch: t sweep_id={id} item=4 step=judge ====");
    // A requested section longer than the tail bound, so the cutoff lands
    // inside it — across multibyte characters — with its outcome line at the
    // section's end.
    let padding = "日".repeat(90_000);
    let mut text = format!(
        "{}\n{padding}\nLOOM_STEP_OUTCOME role=judge target=4 class=noop reason=ci_pending\n",
        header("j-4-1")
    );
    // Then a later dispatch appending more than the tail bound after it.
    text.push_str(&format!("\n{}\nLATERDISPATCH {}\n", header("j-4-2"), "x".repeat(300_000)));
    std::fs::write(&log, text).unwrap();
    let source = StagedStep {
        sweep_id: "j-4-1".into(),
        step: StepRole::Judge,
        item: 4,
        end: StepEnd::Exited(Some(0)),
        log,
        hold_auth_before: None,
    }
    .read();
    let section = source
        .log_text
        .expect("the requested dispatch has a section");
    assert!(section.contains("reason=ci_pending"), "its own outcome stays visible");
    assert!(!section.contains("LATERDISPATCH"), "a later dispatch's bulk is not read");
}

/// #14874 + #14168: a bare, backticked and JSON-framed current-dispatch
/// outcome line all reach the projection the same way: a Judge
/// `class=noop reason=ci_pending` with no journaled verdict projects
/// `noop/no_change` with detail `ci_pending`.
#[test]
fn wrapped_judge_lines_project_like_a_bare_one() {
    for line in [
        "LOOM_STEP_OUTCOME role=judge target=4 class=noop reason=ci_pending",
        "`LOOM_STEP_OUTCOME role=judge target=4 class=noop reason=ci_pending`",
        "{\"type\":\"text\",\"text\":\"LOOM_STEP_OUTCOME role=judge target=4 class=noop \
         reason=ci_pending\\n\"}",
    ] {
        let source = Source::Step(StepSource {
            sweep_id: "j-4-1".into(),
            step: StepRole::Judge,
            item: 4,
            end: StepEnd::Exited(Some(0)),
            log_text: Some(format!(
                "==== loom-daemon dispatch: t sweep_id=j-4-1 item=4 step=judge ====\n{line}\n"
            )),
            hold_auth_before: None,
        });
        let ctx = Context {
            role: "judge",
            repo: REPO,
            host: "host-a",
            now: t(5),
        };
        // A readable empty journal: an unchanged item, so the ledger's own
        // view keeps the line's class.
        let j = journal(vec![]);
        let mut records = records_for(&ctx, &source, Some(&j), &mut RefusalStore::default());
        assert_eq!(records.len(), 1, "{line}");
        let r = records.remove(0);
        assert_eq!(class_reason(&r), ("noop", "no_change"), "{line}");
        assert_eq!(r.detail.as_deref(), Some("ci_pending"), "{line}");
        assert_eq!(r.step.ledger_class.as_deref(), Some("noop"), "{line}");
        assert_eq!(r.step.ledger_reason.as_deref(), Some("ci_pending"), "{line}");
    }
}

/// #14874: the projected record reads its dispatch's own section — a later
/// dispatch's outcome for the same item is not this step's. The selection
/// lives in [`StagedStep::read`]; the record is built from what it read.
#[test]
fn the_projection_reads_only_its_own_dispatchs_section() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    std::fs::write(
        &log,
        "==== loom-daemon dispatch: t sweep_id=j-4-1 item=4 step=judge ====\n\
         LOOM_STEP_OUTCOME role=judge target=4 class=failed reason=crash\n\
         ==== loom-daemon dispatch: t sweep_id=j-4-2 item=4 step=judge ====\n\
         LOOM_STEP_OUTCOME role=judge target=4 class=noop reason=already_judged\n",
    )
    .unwrap();
    for (id, class, reason, detail) in [
        ("j-4-1", "failed", "failed", Some("crash")),
        ("j-4-2", "noop", "no_change", Some("already_judged")),
    ] {
        let source = StagedStep {
            sweep_id: id.into(),
            step: StepRole::Judge,
            item: 4,
            end: StepEnd::Exited(Some(0)),
            log: log.clone(),
            hold_auth_before: None,
        }
        .read();
        let ctx = Context {
            role: "judge",
            repo: REPO,
            host: "host-a",
            now: t(5),
        };
        let mut records =
            records_for(&ctx, &Source::Step(source), None, &mut RefusalStore::default());
        assert_eq!(records.len(), 1, "{id}");
        let r = records.remove(0);
        assert_eq!(class_reason(&r), (class, reason), "{id}");
        assert_eq!(r.detail.as_deref(), detail, "{id}");
    }
    // A sweep the log's headers do not name: no text, so nothing says whether
    // the session wrote a line (#17686).
    let source = StagedStep {
        sweep_id: "j-4-3".into(),
        step: StepRole::Judge,
        item: 4,
        end: StepEnd::Exited(Some(0)),
        log: log.clone(),
        hold_auth_before: None,
    }
    .read();
    assert!(source.log_text.is_none());
    let ctx = Context {
        role: "judge",
        repo: REPO,
        host: "host-a",
        now: t(5),
    };
    let mut records = records_for(&ctx, &Source::Step(source), None, &mut RefusalStore::default());
    assert_eq!(records.len(), 1);
    let r = records.remove(0);
    assert_eq!(class_reason(&r), ("failed", "log_unreadable"));
    assert_eq!(r.detail.as_deref(), None);
}

#[test]
fn emit_drain_emits_through_the_sink_only_for_a_projected_role() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(vec![marker(1, 5, true, CI_MARKER, None)]);
    let repo = "acme/emit-drain";
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        emit_drain(dir.path(), "champion", repo, t(0), None, Some(&j));
        emit_drain(dir.path(), "curator", repo, t(0), None, Some(&j));
    });
    let verdicts: Vec<&PassVerdictRecord> = captured
        .records
        .iter()
        .filter_map(|r| match r {
            crate::telemetry::TelemetryRecord::PassVerdict(v) => Some(v),
            _ => None,
        })
        .collect();
    assert_eq!(verdicts.len(), 1);
    assert_eq!(verdicts[0].repo, repo);
    assert!(refusals::store_path(dir.path()).exists(), "the store is mirrored to disk");
}

/// Behaviour unchanged: draining a Champion step's verdict leaves the
/// registry's step cooldowns (local ledger plus peer broadcasts) as they
/// were. The exporter holds no registry handle; this pins that it stays so.
#[test]
fn the_exporter_leaves_the_registrys_step_cooldowns_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let reg =
        crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir.path(), "", 0);
    let now = Utc::now();
    let before = reg.step_cooldowns(now);
    let j = journal(vec![marker(1, 11277, true, CI_MARKER, None)]);
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        emit_drain(
            dir.path(),
            "champion",
            "acme/unchanged",
            t(0),
            Some(StagedStep {
                sweep_id: "step-champion_merge-11277-1".into(),
                step: StepRole::ChampionMerge,
                item: 11277,
                end: StepEnd::Exited(Some(0)),
                log: dir.path().join("missing.log"),
                hold_auth_before: None,
            }),
            Some(&j),
        );
    });
    // The verdict and, for a Champion merge step, its run fact (#13029).
    assert_eq!(captured.records.len(), 2);
    assert!(captured
        .records
        .iter()
        .any(|r| matches!(r, crate::telemetry::TelemetryRecord::ChampionRun(_))));
    assert_eq!(reg.step_cooldowns(now), before);
}

/// Record-only: the exporter never applies the ledger, writes the forge or
/// runs a command. A source check, so a later edit cannot quietly wire one.
#[test]
fn the_exporter_calls_no_ledger_effect_forge_write_or_command() {
    for (name, source) in [
        ("step_verdict.rs", include_str!("step_verdict.rs")),
        ("step_verdict/champion.rs", include_str!("step_verdict/champion.rs")),
        ("step_verdict/refusals.rs", include_str!("step_verdict/refusals.rs")),
    ] {
        let code: String = source
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "OutcomeLedger",
            "record_step_outcome",
            "effect_of",
            ".record(",
            "Command::new",
            "GhInvocation",
            "gh_invocation",
            "forge_comment",
            "add_labels",
            "forge_mirror",
        ] {
            assert!(!code.contains(forbidden), "{name} uses {forbidden}");
        }
    }
}

#[test]
fn the_store_ttl_drops_an_unseen_refusal() {
    let mut store = RefusalStore::default();
    let seen = refusals::Observed {
        head_sha: None,
        criterion_key: "ci-status",
        reason_key: "a",
        reason: "ci_failing",
        at: t(0),
    };
    store.observe(REPO, 1, &seen);
    store.prune(t(0) + Duration::hours(1));
    assert!(store.gauge(REPO, &champion::GAUGE_REASONS).unwrap()["ci_failing"].0 == 1);
    store.prune(t(0) + Duration::hours(7));
    assert_eq!(store.gauge(REPO, &champion::GAUGE_REASONS).unwrap()["ci_failing"], (0, None));
    assert!(store
        .gauge("other/repo", &champion::GAUGE_REASONS)
        .is_none());
}

/// A marker cut at the journal's bound still projects; the reason key is
/// the cut one (the same cut every time, so the identity is stable).
#[test]
fn a_marker_cut_at_the_journal_bound_still_projects() {
    let long = format!("<!-- champion:reject:ci-status:{} -->", "Check ".repeat(60));
    let cut: String = long
        .chars()
        .take(crate::observability::pick_journal::MAX_MARKER_LEN)
        .collect();
    let (criterion, key, reason) = champion::merge_marker(&cut).unwrap();
    assert_eq!((criterion.as_str(), reason), ("ci-status", "ci_failing"));
    assert!(key.starts_with("Check Check"));
}

// ---------------------------------------------------------------------------
// Judge (#12362)
// ---------------------------------------------------------------------------

fn judge_ctx(now: DateTime<Utc>) -> Context<'static> {
    Context {
        role: "judge",
        ..ctx(now)
    }
}

/// [`one`] with the Judge's context.
fn one_judge(
    source: &Source,
    journal: Option<&Journal>,
    store: &mut RefusalStore,
) -> PassVerdictRecord {
    let mut records = records_for(&judge_ctx(t(5)), source, journal, store);
    assert_eq!(records.len(), 1, "{records:?}");
    records.remove(0)
}

fn judge_step(item: u32, outcome_line: Option<&str>) -> Source {
    judge_step_ending(item, outcome_line, StepEnd::Exited(Some(0)))
}

fn judge_step_ending(item: u32, outcome_line: Option<&str>, end: StepEnd) -> Source {
    let id = format!("step-judge-{item}-1");
    let mut text = format!("==== loom-daemon dispatch: t sweep_id={id} item={item} ====\n");
    if let Some(line) = outcome_line {
        text.push_str(line);
        text.push('\n');
    }
    Source::Step(StepSource {
        sweep_id: id,
        step: StepRole::Judge,
        item,
        end,
        log_text: Some(text),
        hold_auth_before: None,
    })
}

fn verdict_write(minute: u32, number: u32, action: &str, sha: &str) -> JournalEntry {
    JournalEntry::Applied {
        at: t(minute),
        number,
        is_pr: true,
        action: action.to_string(),
        by: "verdict-labels".to_string(),
        head_sha: Some(sha.to_string()),
    }
}

/// The head `forge verdict-gate --sha` journals at the evaluation (#14898).
fn reviewed(minute: u32, number: u32, sha: &str) -> JournalEntry {
    JournalEntry::Reviewed {
        at: t(minute),
        number,
        head_sha: sha.to_string(),
    }
}

#[test]
fn a_judge_step_with_a_verdict_write_is_verdict_with_the_observed_head() {
    let mut store = RefusalStore::default();
    for (action, sha) in [("approved", "aaa111"), ("changes_requested", "bbb222")] {
        let j = journal(vec![verdict_write(1, 31, action, sha)]);
        let mut records = records_for(
            &judge_ctx(t(5)),
            &judge_step(31, Some("LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x")),
            Some(&j),
            &mut store,
        );
        assert_eq!(records.len(), 1);
        let r = records.remove(0);
        assert_eq!(class_reason(&r), ("verdict", action));
        assert_eq!(r.mechanism, "step:judge");
        assert_eq!(r.artifact, "pr");
        assert_eq!(r.step.step.as_deref(), Some("judge"));
        assert_eq!(r.step.reason_set.as_deref(), Some(judge::VERDICT_REASON_SET));
        assert_eq!(r.step.head_sha.as_deref(), Some(sha));
        assert!(r.applied);
    }
}

#[test]
fn a_judge_step_with_a_noop_line_and_no_write_is_that_noop() {
    let mut store = RefusalStore::default();
    let mut records = records_for(
        &judge_ctx(t(5)),
        &judge_step(
            31,
            Some("LOOM_STEP_OUTCOME role=judge target=31 class=noop reason=already_judged"),
        ),
        Some(&journal(vec![])),
        &mut store,
    );
    let r = records.remove(0);
    assert_eq!(class_reason(&r), ("noop", "no_change"));
    assert_eq!(r.step.reason_set.as_deref(), Some(judge::REASON_SET));
    assert!(!r.applied);
    // A line for another target or role is not this step's.
    let mut records = records_for(
        &judge_ctx(t(5)),
        &judge_step(31, Some("LOOM_STEP_OUTCOME role=judge target=99 class=noop reason=x")),
        Some(&journal(vec![])),
        &mut store,
    );
    assert_eq!(class_reason(&records.remove(0)), ("failed", "no_outcome_line"));
}

/// #17686: a step with no line is named from how it ended, and none of those
/// reasons is the one an explicit `class=failed` line gets.
#[test]
fn a_judge_step_with_no_line_is_named_from_its_end() {
    let empty = journal(vec![]);
    for (end, want) in [
        (StepEnd::Exited(Some(0)), "no_outcome_line"),
        (StepEnd::TimedOut, "timeout"),
        (StepEnd::Exited(Some(1)), "exit_nonzero"),
        (StepEnd::Exited(Some(137)), "exit_nonzero"),
        (StepEnd::Cancelled, "cancelled"),
        (StepEnd::Exited(None), "exit_unobserved"),
    ] {
        let r = one_judge(
            &judge_step_ending(31, None, end),
            Some(&empty),
            &mut RefusalStore::default(),
        );
        assert_eq!(class_reason(&r), ("failed", want), "{end:?}");
        assert_eq!(r.step.reason_set.as_deref(), Some("judge_step_v2"), "{end:?}");
        assert_eq!(r.detail, None, "{end:?}");
        assert!(judge::REASONS.contains(&want), "{want} is in the closed set");
        // The session's own word is `failed` whatever the end was.
        let line = "LOOM_STEP_OUTCOME role=judge target=31 class=failed reason=crash";
        let r = one_judge(
            &judge_step_ending(31, Some(line), end),
            Some(&empty),
            &mut RefusalStore::default(),
        );
        assert_eq!(class_reason(&r), ("failed", "failed"), "{end:?}");
        assert_eq!(r.detail.as_deref(), Some("crash"), "{end:?}");
    }
}

/// #17686: a journaled verdict write or CI refusal still outranks the end,
/// line or no line.
#[test]
fn journaled_judge_evidence_outranks_a_missing_line_at_every_end() {
    for end in [
        StepEnd::Exited(Some(0)),
        StepEnd::TimedOut,
        StepEnd::Exited(Some(1)),
        StepEnd::Exited(None),
    ] {
        for action in judge::VERDICT_REASONS {
            let j = journal(vec![verdict_write(1, 31, action, "aaa111")]);
            let r = one_judge(
                &judge_step_ending(31, None, end),
                Some(&j),
                &mut RefusalStore::default(),
            );
            assert_eq!(class_reason(&r), ("verdict", action), "{end:?}");
            assert_eq!(r.step.reason_set.as_deref(), Some("judge_v1"), "{end:?}");
        }
        for reason in ["ci_red", "ci_incomplete"] {
            let text = format!("<!-- judge:ci-refused:{reason} -->");
            let j = journal(vec![marker(1, 31, true, &text, Some("bbb222"))]);
            let r = one_judge(
                &judge_step_ending(31, None, end),
                Some(&j),
                &mut RefusalStore::default(),
            );
            assert_eq!(class_reason(&r), ("refused", reason), "{end:?}");
        }
    }
}

/// #17686: a real Claude Judge log with no line, read through the staged
/// step. The same clean exit whose log, or whose section of it, is not there
/// to read makes no claim about a line.
#[test]
fn only_a_section_that_was_read_reports_no_outcome_line() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("judge.log");
    std::fs::write(
        &log,
        include_str!(
            "../sweep_registry/step_spawn/fixtures/claude_judge_final_message_no_line.txt"
        ),
    )
    .unwrap();
    let project = |sweep_id: &str, log: &Path, end: StepEnd| {
        let staged = StagedStep {
            sweep_id: sweep_id.into(),
            step: StepRole::Judge,
            item: 4242,
            end,
            log: log.to_path_buf(),
            hold_auth_before: None,
        };
        let r = one_judge(
            &Source::Step(staged.read()),
            Some(&journal(vec![])),
            &mut RefusalStore::default(),
        );
        assert_eq!(r.step.class.as_deref(), Some("failed"));
        r.reason.unwrap()
    };
    let own = "step-judge-4242-1795634287";
    let clean = StepEnd::Exited(Some(0));
    assert_eq!(project(own, &log, clean), "no_outcome_line");
    assert_eq!(project("step-judge-4242-9", &log, clean), "log_unreadable");
    let gone = dir.path().join("gone.log");
    assert_eq!(project(own, &gone, clean), "log_unreadable");
    // These ends explain themselves with no log at all.
    assert_eq!(project(own, &gone, StepEnd::TimedOut), "timeout");
    assert_eq!(project(own, &gone, StepEnd::Exited(Some(1))), "exit_nonzero");
}

/// #17686: a line above the tail bound is still the step's line; cutting it
/// off would report a line the session did write as missing.
#[test]
fn an_outcome_line_above_the_tail_bound_is_still_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("judge.log");
    std::fs::write(
        &log,
        format!(
            "==== loom-daemon dispatch: t sweep_id=step-judge-31-1 item=31 ====\n\
             EARLIER OUTPUT\n\
             LOOM_STEP_OUTCOME role=judge target=31 class=noop reason=already_judged\n{}\n",
            "x".repeat(MAX_LOG_TAIL + 10)
        ),
    )
    .unwrap();
    let source = StagedStep {
        sweep_id: "step-judge-31-1".into(),
        step: StepRole::Judge,
        item: 31,
        end: StepEnd::Exited(Some(0)),
        log,
        hold_auth_before: None,
    }
    .read();
    let text = source.log_text.as_deref().unwrap();
    assert!(text.starts_with("LOOM_STEP_OUTCOME"), "read from the line, not before it");
    let r = one_judge(&Source::Step(source), Some(&journal(vec![])), &mut RefusalStore::default());
    assert_eq!(class_reason(&r), ("noop", "no_change"));
}

/// #14898: the line-only `reviewed` fallback carries the head the evaluation
/// named (`forge verdict-gate --sha`, journaled as `Reviewed`) — captured at
/// the evaluation, so a PR that advanced afterwards cannot misattribute the
/// reviewed commit. The projection takes no PR-tip input at all: the
/// journaled head is the only one it can name.
#[test]
fn a_line_only_verdict_carries_the_head_it_was_evaluated_at() {
    let mut store = RefusalStore::default();
    let j = journal(vec![reviewed(1, 31, "aaa111")]);
    let r = one_judge(
        &judge_step(31, Some("LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x")),
        Some(&j),
        &mut store,
    );
    assert_eq!(class_reason(&r), ("verdict", "reviewed"));
    assert_eq!(r.step.reason_set.as_deref(), Some(judge::REASON_SET));
    assert_eq!(r.step.head_sha.as_deref(), Some("aaa111"));
    assert!(!r.applied, "no write was confirmed");
    // The newest evaluation names the head; a stale one never overwrites it.
    let j = journal(vec![reviewed(1, 31, "aaa111"), reviewed(2, 31, "ccc333")]);
    let r = one_judge(
        &judge_step(31, Some("LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x")),
        Some(&j),
        &mut store,
    );
    assert_eq!(r.step.head_sha.as_deref(), Some("ccc333"));
    // Another PR's evaluation is not this one's.
    let j = journal(vec![reviewed(1, 32, "bbb222")]);
    let r = one_judge(
        &judge_step(31, Some("LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x")),
        Some(&j),
        &mut store,
    );
    assert_eq!(r.step.head_sha, None, "no evaluated head of this PR");
}

/// #14898: a confirmed write keeps its verdict — and its evaluated head —
/// when the later read fails: the post-state probe observes nothing
/// (`probe_failed` on the ledger's own view) and the log carries no line,
/// and the projection still stands on the write alone.
#[test]
fn a_confirmed_write_keeps_its_verdict_when_the_later_read_fails() {
    let mut store = RefusalStore::default();
    let j = Journal {
        front_expected: false,
        ..journal(vec![verdict_write(1, 31, "approved", "aaa111")])
    };
    let line = "LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x";
    let r = one_judge(&judge_step(31, Some(line)), Some(&j), &mut store);
    assert_eq!(class_reason(&r), ("verdict", "approved"));
    assert_eq!(r.step.reason_set.as_deref(), Some(judge::VERDICT_REASON_SET));
    assert_eq!(r.step.head_sha.as_deref(), Some("aaa111"));
    assert!(r.applied);
    assert_eq!(r.step.ledger_reason.as_deref(), Some("probe_failed"));
    // The same write with the step's line missing entirely: the posted
    // verdict survives the missing line.
    let r = one_judge(&judge_step(31, None), Some(&j), &mut store);
    assert_eq!(class_reason(&r), ("verdict", "approved"));
    assert_eq!(r.step.head_sha.as_deref(), Some("aaa111"));
}

/// #14898: a write whose own `--sha` was absent (a script roll against an
/// older daemon) takes the head its evaluation named.
#[test]
fn a_write_that_named_no_head_takes_the_evaluated_one() {
    let mut store = RefusalStore::default();
    let j = journal(vec![
        reviewed(1, 31, "aaa111"),
        JournalEntry::Applied {
            at: t(2),
            number: 31,
            is_pr: true,
            action: "changes_requested".to_string(),
            by: "verdict-labels".to_string(),
            head_sha: None,
        },
    ]);
    let r = one_judge(
        &judge_step(31, Some("LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x")),
        Some(&j),
        &mut store,
    );
    assert_eq!(class_reason(&r), ("verdict", "changes_requested"));
    assert_eq!(r.step.reason_set.as_deref(), Some(judge::VERDICT_REASON_SET));
    assert_eq!(r.step.head_sha.as_deref(), Some("aaa111"));
    assert!(r.applied);
}

/// #17083: a Judge's `forge verdict-gate --sha` and `forge verdict-labels
/// --sha` running inside a session container journal into the container's
/// own copy of the step's file — the session transport hands the container
/// that copy, because it cannot reach the host's. With nothing crossing the
/// boundary the host's file stayed missing and the step ended as the
/// line-only `judge_step_v1 / reviewed` (0 of 4,014 Codex Judge verdicts
/// reached `judge_v1` in the week to 2026-12-06). Drained by the transport
/// (`pick_journal::append_relayed` is its host half), the step ends as the
/// write it was, on both outputs: `judge_v1`, with the reviewed head.
#[test]
fn a_verdict_journaled_inside_a_session_container_projects_judge_v1_on_the_host() {
    use crate::observability::pick_journal;
    let dir = tempfile::tempdir().unwrap();
    let name = "step-9f2c-17083.jsonl";
    let host = dir.path().join("host-journal").join(name);
    let in_container = dir
        .path()
        .join("container/tmp/loom-pick-journal")
        .join(name);
    std::fs::create_dir_all(host.parent().unwrap()).unwrap();
    std::fs::create_dir_all(in_container.parent().unwrap()).unwrap();
    let head = "aaa111";
    let line = "LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x";

    // Inside the container: the two subcommands' own journal writes.
    pick_journal::set_test_journal(Some(in_container.clone()));
    pick_journal::record_review(31, head);
    pick_journal::record_verdict(31, "approved", Some(head));
    pick_journal::set_test_journal(None);
    assert_eq!(
        std::fs::read_to_string(&in_container)
            .unwrap()
            .lines()
            .count(),
        2,
        "the container's copy holds both writes"
    );

    // The host's step end with nothing relayed: the reported fallback.
    let before = one_judge(&judge_step(31, Some(line)), None, &mut RefusalStore::default());
    assert_eq!(class_reason(&before), ("verdict", "reviewed"));
    assert_eq!(before.step.reason_set.as_deref(), Some(judge::REASON_SET));

    // The transport drains the container's copy into the host's file.
    assert_eq!(pick_journal::append_relayed(&host, &std::fs::read(&in_container).unwrap()), 2);
    let j = journal(pick_journal::parse(&std::fs::read_to_string(&host).unwrap()));
    assert_eq!(j.entries.len(), 2);

    // The drain's `pass.verdict` record.
    let r = one_judge(&judge_step(31, Some(line)), Some(&j), &mut RefusalStore::default());
    assert_eq!(class_reason(&r), ("verdict", "approved"));
    assert_eq!(r.step.reason_set.as_deref(), Some(judge::VERDICT_REASON_SET));
    assert_eq!(r.step.head_sha.as_deref(), Some(head));
    assert!(r.applied);

    // The root close's verdict of record, from the same evidence.
    let of_record = judge_verdict_of_record(
        StagedStep {
            sweep_id: "step-judge-31-1".into(),
            step: StepRole::Judge,
            item: 31,
            end: StepEnd::Exited(Some(0)),
            log: dir.path().join("missing.log"),
            hold_auth_before: None,
        },
        Some(&j),
    )
    .unwrap();
    assert_eq!(of_record.reason, "approved");
    assert_eq!(of_record.reason_set, judge::VERDICT_REASON_SET);
    assert_eq!(of_record.head_sha.as_deref(), Some(head));
}

/// #14898: both outputs of one judge step — the root close's verdict of
/// record ([`judge_verdict_of_record`]) and the drain's `pass.verdict`
/// record — carry the same verdict, reason set and evaluated head, including
/// when no verified write exists. The log carries an earlier dispatch of the
/// same PR too: only this step's own section contributes.
#[test]
fn the_root_close_and_the_record_carry_the_same_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let item = 31;
    let id = "step-judge-31-1";
    let headless_write = || JournalEntry::Applied {
        at: t(2),
        number: item,
        is_pr: true,
        action: "approved".to_string(),
        by: judge::VERDICT_BY.to_string(),
        head_sha: None,
    };
    for (name, entries, with_write, expected_head) in [
        (
            "approval",
            vec![verdict_write(1, item, "approved", "aaa111")],
            true,
            Some("aaa111"),
        ),
        (
            "changes",
            vec![verdict_write(1, item, "changes_requested", "bbb222")],
            true,
            Some("bbb222"),
        ),
        ("line-only", vec![reviewed(1, item, "ccc333")], false, Some("ccc333")),
        ("no verified write", vec![], false, None),
        (
            "another evaluation after a headless write",
            vec![
                reviewed(1, item, "aaa111"),
                headless_write(),
                reviewed(3, item, "bbb222"),
            ],
            true,
            Some("aaa111"),
        ),
        (
            "only another PR or later evaluations",
            vec![
                reviewed(1, 32, "aaa111"),
                headless_write(),
                reviewed(2, item, "bbb222"),
            ],
            true,
            None,
        ),
        (
            "an evaluation stamped after the write",
            vec![reviewed(3, item, "bbb222"), headless_write()],
            true,
            None,
        ),
    ] {
        let j = journal(entries);
        let line = "LOOM_STEP_OUTCOME role=judge target=31 class=verdict reason=x";
        // The file carries an earlier dispatch of the same PR too — only
        // this step's own section is its evidence, as `StagedStep::read`
        // cuts it; the record's source gets that same section.
        let own_section = format!("{line}\n");
        let log_text = format!(
            "==== loom-daemon dispatch: t sweep_id=step-judge-31-0 item=31 ====\n\
             LOOM_STEP_OUTCOME role=judge target=31 class=noop reason=already_judged\n\
             ==== loom-daemon dispatch: t sweep_id={id} item=31 ====\n{own_section}"
        );
        let log = dir.path().join(format!("{name}.log"));
        std::fs::write(&log, &log_text).unwrap();
        let staged = StagedStep {
            sweep_id: id.to_string(),
            step: StepRole::Judge,
            item,
            end: StepEnd::Exited(Some(0)),
            log,
            hold_auth_before: None,
        };
        let source = Source::Step(StepSource {
            sweep_id: id.to_string(),
            step: StepRole::Judge,
            item,
            end: StepEnd::Exited(Some(0)),
            log_text: Some(own_section),
            hold_auth_before: None,
        });
        let mut records =
            records_for(&judge_ctx(t(5)), &source, Some(&j), &mut RefusalStore::default());
        assert_eq!(records.len(), 1, "{name}");
        let record = records.remove(0);
        let root = judge_verdict_of_record(staged, Some(&j)).expect(name);
        assert_eq!(root.class, "verdict", "{name}");
        assert_eq!(Some(root.reason.as_str()), record.reason.as_deref(), "{name}");
        assert_eq!(root.reason_set, record.step.reason_set.as_deref().unwrap(), "{name}");
        assert_eq!(root.head_sha.as_deref(), expected_head, "{name}");
        assert_eq!(root.head_sha, record.step.head_sha, "{name}");
        assert_eq!(record.applied, with_write, "{name}");
    }
}

/// #14898: the close peeks the step's journal without consuming it, and the
/// detached drain still emits its record from the same evidence — verdict,
/// reason set, evaluated head and sweep id all present.
#[test]
fn the_drain_still_emits_the_judge_record_the_close_projected_from() {
    let dir = tempfile::tempdir().unwrap();
    let id = "step-judge-41-1";
    let log = dir.path().join("judge.log");
    std::fs::write(
        &log,
        format!(
            "==== loom-daemon dispatch: t sweep_id={id} item=41 ====\n\
             LOOM_STEP_OUTCOME role=judge target=41 class=verdict reason=x\n"
        ),
    )
    .unwrap();
    let j = journal(vec![verdict_write(1, 41, "approved", "aaa111")]);
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        emit_drain(
            dir.path(),
            "judge",
            REPO,
            t(0),
            Some(StagedStep {
                sweep_id: id.into(),
                step: StepRole::Judge,
                item: 41,
                end: StepEnd::Exited(Some(0)),
                log,
                hold_auth_before: None,
            }),
            Some(&j),
        );
    });
    let verdicts: Vec<&PassVerdictRecord> = captured
        .records
        .iter()
        .filter_map(|r| match r {
            crate::telemetry::TelemetryRecord::PassVerdict(v) => Some(v),
            _ => None,
        })
        .collect();
    assert_eq!(verdicts.len(), 1, "{:?}", captured.records);
    let r = verdicts[0];
    assert_eq!(class_reason(r), ("verdict", "approved"));
    assert_eq!(r.step.reason_set.as_deref(), Some(judge::VERDICT_REASON_SET));
    assert_eq!(r.step.head_sha.as_deref(), Some("aaa111"));
    assert_eq!(r.step.sweep_id.as_deref(), Some(id));
}

#[test]
fn a_tick_with_two_verdicts_on_two_prs_projects_two_records_and_a_claim_none() {
    let mut store = RefusalStore::default();
    let j = journal(vec![
        verdict_write(1, 10, "approved", "aaa"),
        verdict_write(2, 11, "changes_requested", "bbb"),
        JournalEntry::Applied {
            at: t(3),
            number: 12,
            is_pr: true,
            action: "claimed".into(),
            by: "lease".into(),
            head_sha: None,
        },
    ]);
    let source = Source::Tick { started_at: t(0) };
    let records = records_for(&judge_ctx(t(5)), &source, Some(&j), &mut store);
    let got: Vec<_> = records
        .iter()
        .map(|r| (r.number, r.reason.clone().unwrap(), r.step.head_sha.clone().unwrap()))
        .collect();
    assert_eq!(
        got,
        [
            (10, "approved".into(), "aaa".into()),
            (11, "changes_requested".into(), "bbb".into())
        ]
    );
    let again = records_for(&judge_ctx(t(5)), &source, Some(&j), &mut store);
    assert_eq!(
        records.iter().map(|r| &r.step.fact_id).collect::<Vec<_>>(),
        again.iter().map(|r| &r.step.fact_id).collect::<Vec<_>>(),
        "fact_id is stable across re-emits in the same hour"
    );
    let idle = records_for(&judge_ctx(t(5)), &source, Some(&journal(vec![])), &mut store);
    assert!(idle.is_empty(), "an idle tick projects nothing");
}

/// #12715: a requeue or skip names its gate, carries the sweep id and the raw
/// token, and is never ledgered `failed` even with no readable journal.
#[test]
fn a_stop_projects_the_gate_it_names_and_is_never_ledger_failed() {
    let stop = |outcome: &str, reason: &str| {
        let Source::Step(mut s) = step(StepRole::ChampionMerge, 9, Some(outcome)) else {
            unreachable!()
        };
        let text = s
            .log_text
            .take()
            .unwrap()
            .replace(&format!("outcome={outcome}"), &format!("outcome={outcome} reason={reason}"));
        s.log_text = Some(text);
        Source::Step(s)
    };
    for (outcome, reason, want) in [
        ("skipped", "facts_unread", "facts_unread"),
        ("skipped", "janitor_rc3", "janitor_rc3"),
        ("skipped", "verdict_rc11", "verdict_rc11"),
        ("requeued", "ci_pending", "ci_pending"),
        ("requeued", "mergeable_unknown", "mergeable_unknown"),
        ("requeued", "pin_missing", "pin_missing"),
        ("requeued", "guard_refused", "guard_refused"),
        ("requeued", "merge_rc7", "merge_rc7"),
        ("requeued", "sequenced_hold", "sequenced_hold"),
        ("requeued", "merge_rc123", "unspecified"),
        ("requeued", "bogus", "unspecified"),
    ] {
        for journal in [None, Some(journal(vec![]))] {
            let r =
                one(&stop(outcome, reason), journal.as_ref(), &mut RefusalStore::default(), t(5));
            assert_eq!(class_reason(&r), ("noop", want), "{outcome} {reason}");
            assert_eq!(r.detail.as_deref(), Some(reason));
            assert_ne!(r.step.ledger_class.as_deref(), Some("failed"), "{outcome} {reason}");
            assert_eq!(r.step.ledger_reason.as_deref(), Some(outcome));
            assert_eq!(r.step.sweep_id.as_deref(), Some("step-champion_merge-9-1"));
            assert!(champion::MERGE_REASONS.contains(&want) || want.starts_with("merge_rc"));
        }
    }
}

/// #16588: a Champion merge step whose session could not reach the status
/// broker its target requires names the typed token, and every projection
/// keeps it: `pass.verdict` reads `noop broker_unavailable`
/// (#16710: `noop host_checkout_required` for a protected merge met in a
/// private seat) instead of coercing the stop to `unspecified`, the ledger's record-only
/// view carries the token rather than the bare outcome word, and a released
/// lease naming it backs a missing step line.
#[test]
fn a_placement_miss_keeps_its_typed_reason() {
    for miss in ["broker_unavailable", "host_checkout_required"] {
        assert_eq!(champion::MERGE_REASON_SET, "champion_merge_v5");
        assert!(champion::STOP_REASONS.contains(&miss));
        assert_eq!(champion::stop_reason(Some(miss)), miss);
        for outcome in ["requeued", "skipped"] {
            let Source::Step(mut s) = step(StepRole::ChampionMerge, 9, Some(outcome)) else {
                unreachable!()
            };
            let text = s.log_text.take().unwrap().replace(
                &format!("outcome={outcome}"),
                &format!("outcome={outcome} reason={miss}"),
            );
            s.log_text = Some(text);
            let r =
                one(&Source::Step(s), Some(&journal(vec![])), &mut RefusalStore::default(), t(5));
            assert_eq!(class_reason(&r), ("noop", miss), "{outcome}");
            assert_eq!(r.detail.as_deref(), Some(miss), "{outcome}");
            assert_eq!(r.step.reason_set.as_deref(), Some("champion_merge_v5"));
            assert_eq!(r.step.ledger_reason.as_deref(), Some(miss), "{outcome}");
            assert_ne!(r.step.ledger_class.as_deref(), Some("failed"), "{outcome}");
        }
        // The released lease is the fallback when the step log has no line.
        let released = JournalEntry::Released {
            at: t(3),
            number: 9,
            outcome: "skipped".to_string(),
            reason: Some(miss.to_string()),
        };
        let r = one(
            &step(StepRole::ChampionMerge, 9, None),
            Some(&journal(vec![released])),
            &mut RefusalStore::default(),
            t(5),
        );
        assert_eq!(class_reason(&r), ("noop", miss));
    }
}

/// A Doctor or Curator step's source: its log ends with the step's
/// `LOOM_STEP_OUTCOME` line (none when `line` is `None`).
fn role_step(role: StepRole, item: u32, line: Option<(&str, &str)>) -> Source {
    let id = format!("step-{}-{item}-1", role.as_str());
    let mut text = format!("==== loom-daemon dispatch: t sweep_id={id} item={item} ====\n");
    if let Some((class, reason)) = line {
        text.push_str(&format!(
            "LOOM_STEP_OUTCOME role={} target={item} class={class} reason={reason}\n",
            role.role_name()
        ));
    }
    Source::Step(StepSource {
        sweep_id: id,
        step: role,
        item,
        end: StepEnd::Exited(Some(0)),
        log_text: Some(text),
        hold_auth_before: None,
    })
}

fn one_for(role: &'static str, source: &Source, journal: Option<&Journal>) -> PassVerdictRecord {
    let ctx = Context { role, ..ctx(t(5)) };
    let mut records = records_for(&ctx, source, journal, &mut RefusalStore::default());
    assert_eq!(records.len(), 1, "{records:?}");
    records.remove(0)
}

#[test]
fn every_doctor_result_class_projects_its_reason() {
    for (line, class, reason) in [
        (Some(("verdict", "fixed")), "verdict", "fixed_pushed"),
        (Some(("noop", "no_fix_needed")), "noop", "no_change"),
        (Some(("refused", "escalated")), "refused", "escalated"),
        (Some(("refused", "gave-up")), "refused", "gave_up"),
        (Some(("failed", "crash")), "failed", "failed"),
        (None, "failed", "failed"),
    ] {
        let r = one_for("doctor", &role_step(StepRole::Doctor, 77, line), Some(&journal(vec![])));
        assert_eq!(class_reason(&r), (class, reason), "{line:?}");
        assert_eq!(r.mechanism, "step:doctor");
        assert_eq!(r.artifact, "pr");
        assert_eq!(r.step.step.as_deref(), Some("doctor"));
        assert_eq!(r.step.reason_set.as_deref(), Some(doctor::REASON_SET));
        assert_eq!(r.step.sweep_id.as_deref(), Some("step-doctor-77-1"));
        assert!(doctor::REASONS.contains(&reason));
        assert_eq!(r.step.head_sha, None, "no journaled head, none guessed");
        assert_eq!(r.step.proposal_label, None);
    }
}

#[test]
fn a_doctor_record_takes_its_head_from_the_journal_only() {
    let j = journal(vec![marker(
        1,
        77,
        true,
        "<!-- loom:doctor-note -->",
        Some("def5678"),
    )]);
    let r =
        one_for("doctor", &role_step(StepRole::Doctor, 77, Some(("verdict", "fixed"))), Some(&j));
    assert_eq!(r.step.head_sha.as_deref(), Some("def5678"));
    assert_eq!(r.detail.as_deref(), Some("fixed"));
}

/// #16102: the head `forge doctor-handback` confirmed names the repaired
/// head. It wins over a marker's whatever the journal order, since the
/// hand-back is the write that verified the PR is at the pushed SHA.
#[test]
fn a_doctor_record_prefers_the_head_its_hand_back_confirmed() {
    let source = role_step(StepRole::Doctor, 77, Some(("verdict", "fixed")));
    let hand_back = applied_at_head(2, 77, "handed_back", "doctor-handback", "abc1234");
    let note = marker(1, 77, true, "<!-- loom:doctor-note -->", Some("def5678"));
    for entries in [
        vec![note.clone(), hand_back.clone()],
        vec![hand_back.clone(), note],
        vec![hand_back],
    ] {
        let r = one_for("doctor", &source, Some(&journal(entries)));
        assert_eq!(r.step.head_sha.as_deref(), Some("abc1234"));
        assert_eq!(class_reason(&r), ("verdict", "fixed_pushed"));
        assert!(!r.applied, "a legacy entry may describe a race");
    }
}

/// Only the hand-back's own write supplies a head: another writer's
/// `Applied`, or a hand-back entry that named none, leaves the record to its
/// marker fallback, so with no marker it carries none.
#[test]
fn only_the_hand_back_write_supplies_a_doctor_head() {
    let source = role_step(StepRole::Doctor, 77, Some(("verdict", "fixed")));
    let bare = JournalEntry::Applied {
        at: t(1),
        number: 77,
        is_pr: true,
        action: "handed_back".to_string(),
        by: "doctor-handback".to_string(),
        head_sha: None,
    };
    for entry in [
        applied_at_head(1, 77, "approved", "verdict-labels", "abc1234"),
        applied_at_head(1, 77, "handed_back", "another-command", "abc1234"),
        bare,
    ] {
        let r = one_for("doctor", &source, Some(&journal(vec![entry])));
        assert_eq!(r.step.head_sha, None, "no journaled head, none guessed");
    }
    // With a marker head and no hand-back head, the marker's stays.
    let j = journal(vec![
        marker(1, 77, true, "<!-- loom:doctor-note -->", Some("def5678")),
        applied_at_head(2, 78, "handed_back", "doctor-handback", "abc1234"),
    ]);
    let r = one_for("doctor", &source, Some(&j));
    assert_eq!(r.step.head_sha.as_deref(), Some("def5678"), "another item's entry");
}

/// #16102: the hand-back entry is a write, so the ledger's record-only view
/// reads the item as moved — `verdict`, the same effect `record_verdict` has
/// for a Judge step. Without it the same step's item reads unchanged.
#[test]
fn a_journaled_hand_back_reads_as_a_moved_item_to_the_ledger() {
    let source = role_step(StepRole::Doctor, 77, Some(("verdict", "fixed")));
    let j = journal(vec![applied_at_head(
        2,
        77,
        "handed_back",
        "doctor-handback",
        "abc1234",
    )]);
    let r = one_for("doctor", &source, Some(&j));
    assert_eq!(class_reason(&r), ("verdict", "fixed_pushed"));
    assert_eq!(r.step.ledger_class.as_deref(), Some("verdict"));
    assert_eq!(r.step.ledger_reason.as_deref(), Some("fixed"));
    let r = one_for("doctor", &source, Some(&journal(vec![])));
    assert_eq!(r.step.ledger_class.as_deref(), Some("failed"));
}

/// A hand-back outcome `forge doctor-handback` journaled on PR `number`.
fn hand_back(minute: u32, number: u32, action: &str, head: Option<&str>) -> JournalEntry {
    JournalEntry::Applied {
        at: t(minute),
        number,
        is_pr: true,
        action: action.to_string(),
        by: "doctor-handback".to_string(),
        head_sha: head.map(str::to_string),
    }
}

/// #17555, the 2AMLogic/2am#9241 row: the hand-back confirmed the pushed
/// head, answered `FAILED`, and the retry answered `CLAIM-LOST`, so the only
/// hand-back line in the journal is `handback_failed`. The step ended
/// `fixed`; its record names the 40-character head and does not say a
/// hand-back held.
#[test]
fn a_doctor_record_names_the_head_a_failed_hand_back_confirmed() {
    const HEAD: &str = "a74443b8d48295b67c4880a07cb4fabdaac2d8a6";
    let source = role_step(StepRole::Doctor, 77, Some(("verdict", "fixed")));
    let j = journal(vec![
        act(1, 77, "claimed"),
        hand_back(2, 77, "handback_failed", Some(HEAD)),
    ]);
    let r = one_for("doctor", &source, Some(&j));
    assert_eq!(class_reason(&r), ("verdict", "fixed_pushed"));
    assert_eq!(r.step.head_sha.as_deref(), Some(HEAD));
    assert_eq!(HEAD.len(), 40);
    assert_eq!(r.step.ledger_class.as_deref(), Some("verdict"));
    assert_eq!(r.step.ledger_reason.as_deref(), Some("fixed"));
    assert!(!r.applied, "the hand-back did not hold by its own account");
    // The retry that did hold makes it both: either line names the head.
    let j = journal(vec![
        act(1, 77, "claimed"),
        hand_back(2, 77, "handback_failed", Some(HEAD)),
        hand_back(3, 77, "handback_succeeded", Some(HEAD)),
    ]);
    let r = one_for("doctor", &source, Some(&j));
    assert_eq!(r.step.head_sha.as_deref(), Some(HEAD));
    assert!(r.applied);
    // A step that ended `failed` on that hand-back keeps the head too.
    let failed = role_step(StepRole::Doctor, 77, Some(("failed", "handback_failed")));
    let j = journal(vec![hand_back(2, 77, "handback_failed", Some(HEAD))]);
    let r = one_for("doctor", &failed, Some(&j));
    assert_eq!(class_reason(&r), ("failed", "failed"));
    assert_eq!(r.step.head_sha.as_deref(), Some(HEAD));
    assert!(!r.applied);
}

#[test]
fn a_newer_race_controls_applied_without_erasing_an_earlier_confirmed_head() {
    let source = role_step(StepRole::Doctor, 77, Some(("verdict", "fixed")));
    let j = journal(vec![
        hand_back(1, 77, "handback_succeeded", Some("abc1234")),
        hand_back(2, 77, "handback_raced", None),
    ]);
    let r = one_for("doctor", &source, Some(&j));
    assert_eq!(r.step.head_sha.as_deref(), Some("abc1234"));
    assert!(!r.applied);
}

/// #17555: the `fixed_pushed`, `verdict` / `fixed` rows with no head, and
/// what tells them apart. The ledger reads `verdict` on the claim write
/// alone, so it says nothing about a push; `applied` says whether a
/// hand-back that held is behind the `fixed`.
#[test]
fn applied_separates_a_same_sha_hand_back_from_a_fixed_with_no_hand_back_behind_it() {
    let source = role_step(StepRole::Doctor, 77, Some(("verdict", "fixed")));
    for (entries, applied, why) in [
        // The claim alone: no hand-back was journaled by this step.
        (vec![act(1, 77, "claimed")], false, "claim only"),
        // A same-SHA hand-back that held: nothing was pushed.
        (
            vec![
                act(1, 77, "claimed"),
                hand_back(2, 77, "handback_succeeded", None),
            ],
            true,
            "same-SHA hand-back",
        ),
        // Another PR's hand-back, or another command's line, is not this one's.
        (
            vec![
                act(1, 77, "claimed"),
                hand_back(2, 78, "handback_succeeded", None),
            ],
            false,
            "another PR",
        ),
        (
            vec![
                act(1, 77, "claimed"),
                applied_at_head(2, 77, "approved", "verdict-labels", "abc"),
            ],
            false,
            "another command",
        ),
    ] {
        let r = one_for("doctor", &source, Some(&journal(entries)));
        assert_eq!(class_reason(&r), ("verdict", "fixed_pushed"), "{why}");
        assert_eq!(r.step.ledger_class.as_deref(), Some("verdict"), "{why}");
        assert_eq!(r.step.ledger_reason.as_deref(), Some("fixed"), "{why}");
        assert_eq!(r.step.head_sha, None, "{why}");
        assert_eq!(r.applied, applied, "{why}");
    }
    // A held hand-back is behind a `verdict` only: a step with no outcome
    // line projects `failed`, and that verdict rests on no write.
    let no_line = role_step(StepRole::Doctor, 77, None);
    let j = journal(vec![hand_back(2, 77, "handback_succeeded", Some("abc1234"))]);
    let r = one_for("doctor", &no_line, Some(&j));
    assert_eq!(class_reason(&r), ("failed", "failed"));
    assert!(!r.applied);
}

#[test]
fn a_doctor_hand_off_write_is_escalated_whatever_the_line_says() {
    let j = journal(vec![JournalEntry::Applied {
        at: t(2),
        number: 77,
        is_pr: true,
        action: "escalated".to_string(),
        by: "operator_decision".to_string(),
        head_sha: None,
    }]);
    let r =
        one_for("doctor", &role_step(StepRole::Doctor, 77, Some(("verdict", "fixed"))), Some(&j));
    assert_eq!(class_reason(&r), ("refused", "escalated"));
    assert!(r.applied);
}

#[test]
fn a_doctor_step_with_no_journal_still_emits() {
    let r = one_for("doctor", &role_step(StepRole::Doctor, 77, Some(("noop", "x"))), None);
    assert_eq!(class_reason(&r), ("noop", "no_change"));
    assert_eq!(r.step.ledger_reason.as_deref(), Some("probe_failed"));
}

#[test]
fn every_curator_result_class_projects_its_reason() {
    for (line, class, reason) in [
        (Some(("verdict", "curated")), "verdict", "curated"),
        (Some(("verdict", "unheard_of")), "verdict", "curated"),
        (Some(("verdict", "rescoped")), "verdict", "rescoped"),
        (Some(("verdict", "closed")), "verdict", "closed"),
        (Some(("verdict", "decomposed")), "verdict", "decomposed"),
        (Some(("verdict", "routed_operator")), "refused", "routed_operator"),
        (Some(("refused", "needs_human")), "refused", "routed_operator"),
        (Some(("noop", "already_curated")), "noop", "noop"),
        (Some(("failed", "x")), "failed", "failed"),
        (None, "failed", "failed"),
    ] {
        let r = one_for("curator", &role_step(StepRole::Curator, 5, line), Some(&journal(vec![])));
        let class = if reason == "routed_operator" {
            "refused"
        } else {
            class
        };
        assert_eq!(class_reason(&r), (class, reason), "{line:?}");
        assert_eq!(r.mechanism, "step:curator");
        assert_eq!(r.artifact, "issue");
        assert_eq!(r.step.step.as_deref(), Some("curator"));
        assert_eq!(r.step.reason_set.as_deref(), Some(curator::REASON_SET));
        assert!(curator::REASONS.contains(&reason));
        assert_eq!(r.step.proposal_label, None, "curated is not a Champion proposal label");
    }
}

#[test]
fn curator_journaled_writes_outrank_the_outcome_line() {
    let curated = journal(vec![act(2, 5, "curated")]);
    let r =
        one_for("curator", &role_step(StepRole::Curator, 5, Some(("noop", "x"))), Some(&curated));
    assert_eq!(class_reason(&r), ("verdict", "curated"));
    assert!(r.applied);
    let parked = journal(vec![applied(2, 5, "blocked", "park_record")]);
    let r = one_for(
        "curator",
        &role_step(StepRole::Curator, 5, Some(("verdict", "curated"))),
        Some(&parked),
    );
    assert_eq!(class_reason(&r), ("refused", "routed_operator"));
    let escalated = journal(vec![applied(2, 5, "escalated", "operator_decision")]);
    let r = one_for("curator", &role_step(StepRole::Curator, 5, None), Some(&escalated));
    assert_eq!(class_reason(&r), ("refused", "routed_operator"));
}

#[test]
fn a_role_tick_projects_nothing_for_doctor_curator_or_judge() {
    assert!(projector("judge").is_some());
    assert!(projector("doctor").is_some() && projector("curator").is_some());
    for role in ["doctor", "curator", "judge"] {
        let ctx = Context { role, ..ctx(t(5)) };
        let j = journal(vec![act(1, 5, "curated")]);
        let source = Source::Tick { started_at: t(0) };
        assert!(records_for(&ctx, &source, Some(&j), &mut RefusalStore::default()).is_empty());
    }
}

fn ci_refusal(minute: u32, class: &str, head: &str) -> JournalEntry {
    marker(minute, 88, true, &format!("<!-- judge:ci-refused:{class} -->"), Some(head))
}

#[test]
fn a_judge_ci_refusal_projects_its_class_and_head() {
    for (class, reason) in [("ci_red", "ci_red"), ("ci_incomplete", "ci_incomplete")] {
        let j = journal(vec![ci_refusal(2, class, "abc1234")]);
        let r =
            one_for("judge", &role_step(StepRole::Judge, 88, Some(("refused", "ci"))), Some(&j));
        assert_eq!(class_reason(&r), ("refused", reason));
        assert_eq!(r.step.reason_set.as_deref(), Some(judge::REASON_SET));
        assert_eq!(r.step.step.as_deref(), Some("judge"));
        assert_eq!(r.step.head_sha.as_deref(), Some("abc1234"));
        assert_eq!(r.artifact, "pr");
    }
}

#[test]
fn a_judge_step_without_a_refusal_passes_its_outcome_through() {
    for (line, class, reason) in [
        (Some(("verdict", "approved")), "verdict", "reviewed"),
        (Some(("noop", "x")), "noop", "no_change"),
        (Some(("refused", "x")), "refused", "declined"),
        (Some(("failed", "x")), "failed", "failed"),
        // #17686: no line at all is not the session saying `failed`.
        (None, "failed", "no_outcome_line"),
    ] {
        let r = one_for("judge", &role_step(StepRole::Judge, 88, line), Some(&journal(vec![])));
        assert_eq!(class_reason(&r), (class, reason), "{line:?}");
        assert!(judge::REASONS.contains(&reason));
        assert_eq!(r.step.head_sha, None);
    }
}

fn champion_dispatch_header(sweep_id: &str, item: u32) -> String {
    format!(
        "==== loom-daemon dispatch: 2026-12-13T07:00:00Z sweep_id={sweep_id} item={item} step=champion_merge ====\n"
    )
}

fn codex_champion_reply_log(sweep_id: &str, item: u32, reply_tail: &str) -> String {
    format!(
        "{}\
         spawn-worker: runtime=codex (from global-environment)\n\
         # LOOM_RUNTIME_RESOLVED runtime=codex\n\
         # LOOM_CLI_START runtime=codex\n\
         user\n\
         `CHAMPION-STEP mode=<pr|issue|non-item> item=<N|-> outcome=<merged|held|not-eligible>`\n\
         codex\n\
         {reply_tail}\n\
         tokens used\n\
         53,715\n\
         # LOOM_TERMINAL_RESULT v=4 provider=codex account=agent-4 category=SUCCESS exit_code=0 model=gpt-6.2-sol effort=medium tier=none\n",
        champion_dispatch_header(sweep_id, item),
    )
}

fn claude_champion_reply_log(sweep_id: &str, item: u32, reply_tail: &str) -> String {
    format!(
        "{}\
         spawn-worker: runtime=claude (from global-environment)\n\
         # LOOM_RUNTIME_RESOLVED runtime=claude\n\
         # LOOM_CLI_START runtime=claude\n\
         {reply_tail}\n\
         [2026-12-13T07:01:00Z] [INFO] Claude CLI completed successfully\n\
         [2026-12-13T07:01:00Z] [INFO] Claude wrapper exiting with code 0\n\
         [claude-wrapper] reaping 3 residual process(es) in process group 1168880 at exit (#6192): 1176827 1176851 1177151\n",
        champion_dispatch_header(sweep_id, item),
    )
}

fn champion_span_and_verdict(
    log: &Path,
    sweep_id: &str,
    item: u32,
    runtime: &str,
    journal: Option<&Journal>,
) -> (crate::telemetry::trace::TraceAttributes, PassVerdictRecord) {
    champion_span_and_verdict_at_exit(log, sweep_id, item, runtime, 0, journal)
}

fn champion_span_and_verdict_at_exit(
    log: &Path,
    sweep_id: &str,
    item: u32,
    runtime: &str,
    exit_code: i32,
    journal: Option<&Journal>,
) -> (crate::telemetry::trace::TraceAttributes, PassVerdictRecord) {
    use crate::sweep_registry::step_spawn::{capture, span};
    let role = StepRole::ChampionMerge;
    let line = capture::read_outcome_line(log, sweep_id, role, item);
    let section = capture::section_outcome(log, sweep_id, role, item);
    let end = StepEnd::Exited(Some(exit_code));
    let tick = capture::tick_outcome(role, end, line.as_ref());
    let (_, span_attrs) = span::sweep_close(
        end,
        line.as_ref(),
        &tick,
        role,
        Some(runtime),
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
        section.as_ref(),
        None,
    );
    let staged = StagedStep {
        sweep_id: sweep_id.to_string(),
        step: role,
        item,
        end,
        log: log.to_path_buf(),
        hold_auth_before: None,
    };
    let record = one(&Source::Step(staged.read()), journal, &mut RefusalStore::default(), t(5));
    (span_attrs, record)
}

#[test]
fn wrapped_champion_merge_outcomes_reach_span_and_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step-champion_merge-7.log");
    let sweep_id = "step-champion_merge-7-1797148285";
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    type LogBuilder = fn(&str, u32, &str) -> String;
    let formats: &[(&str, &str, LogBuilder)] = &[
        ("codex-backtick", "codex", |id, item, line| {
            codex_champion_reply_log(id, item, &format!("Summary for PR #{item}.\n\n`{line}`"))
        }),
        ("codex-interleaved", "codex", |id, item, line| {
            codex_champion_reply_log(
                id,
                item,
                &format!(
                    "Summary for PR #{item}.\n\n`{line}`\n[2026-12-13T07:01:00Z] spawn-codex: session finished"
                ),
            )
        }),
        ("codex-captured-stdout", "codex", |id, item, line| {
            format!(
                "{}# LOOM_CLI_START runtime=codex transport=direct stdout_capture=current capture_lines=1\n{line}\n\n\
                 # LOOM_CODEX_STDOUT_BEGIN current\n{line}\n# LOOM_CODEX_STDOUT_END current\n",
                champion_dispatch_header(id, item)
            )
        }),
        ("codex-json-agent-message", "codex", |id, item, line| {
            codex_champion_reply_log(
                id,
                item,
                &format!(
                    r#"{{"type":"item.completed","item":{{"id":"item_1","type":"agent_message","text":"Summary for PR #{item}.\n\n{line}"}}}}"#
                ),
            )
            .replace(
                "# LOOM_CLI_START runtime=codex\n",
                "# LOOM_CLI_START runtime=codex output_format=json\n",
            )
        }),
        ("codex-json-text", "codex", |id, item, line| {
            codex_champion_reply_log(
                id,
                item,
                &format!(r#"{{"type":"text","text":"Summary for PR #{item}.\n\n{line}\n"}}"#),
            )
        }),
        ("claude-backtick", "claude", |id, item, line| {
            claude_champion_reply_log(id, item, &format!("Summary for PR #{item}.\n\n`{line}`"))
        }),
        ("claude-json-assistant", "claude", |id, item, line| {
            claude_champion_reply_log(
                id,
                item,
                &format!(
                    r#"{{"type":"assistant","message":{{"role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"Summary for PR #{item}.\n\n{line}\n"}}]}}}}"#
                ),
            )
        }),
        ("claude-json-text", "claude", |id, item, line| {
            claude_champion_reply_log(
                id,
                item,
                &format!(r#"{{"type":"text","text":"Summary for PR #{item}.\n\n{line}\n"}}"#),
            )
        }),
        ("opencode-json", "opencode", |id, item, line| {
            let text = serde_json::json!({
                "type": "text", "sessionID": "ses_champion",
                "part": {"type": "text", "text": format!("Summary for PR #{item}.\n\n{line}")}
            });
            format!(
                "{}# LOOM_CLI_START runtime=opencode\n{text}\n{}\n",
                champion_dispatch_header(id, item),
                r#"{"type":"step_finish","sessionID":"ses_champion","part":{"type":"step-finish","reason":"stop"}}"#
            )
        }),
        ("antigravity-json", "agy", |id, item, line| {
            let fixture =
                include_str!("../../tests/fixtures/agy/stream-json-1.5.18-6386224290725888.jsonl");
            let (events, result) = fixture.trim_end().rsplit_once('\n').unwrap();
            let mut result: serde_json::Value = serde_json::from_str(result).unwrap();
            result["result"]["response"] =
                serde_json::json!(format!("Summary for PR #{item}.\n\n{line}\n"));
            format!(
                "{}# LOOM_CLI_START runtime=agy\n{events}\n{result}\n",
                champion_dispatch_header(id, item)
            )
        }),
        ("pi-json", "pi", |id, item, line| {
            let message = serde_json::json!({
                "role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": line}]
            });
            let end = serde_json::json!({"type": "message_end", "message": message});
            let trailer = serde_json::json!({"type": "agent_end", "messages": [message]});
            format!(
                "{}# LOOM_CLI_START runtime=pi\n{end}\n{trailer}\n",
                champion_dispatch_header(id, item)
            )
        }),
        ("kimi-json", "kimi", |id, item, line| {
            let message = serde_json::json!({"role": "assistant", "content": line});
            let trailer = serde_json::json!({"role": "meta", "type": "session.resume_hint"});
            format!(
                "{}# LOOM_CLI_START runtime=kimi\n{message}\n{trailer}\n",
                champion_dispatch_header(id, item)
            )
        }),
    ];

    let no_writes = journal(vec![]);
    for (fmt_name, runtime, build_log) in formats {
        for (line, want_class, want_reason) in [
            ("CHAMPION-STEP mode=pr item=7 outcome=merged".to_string(), "verdict", "merged"),
            (format!("CHAMPION-STEP mode=pr item=7 outcome=held head={head}"), "noop", "held"),
            (
                "CHAMPION-STEP mode=pr item=7 outcome=not-eligible".to_string(),
                "refused",
                "not_eligible",
            ),
        ] {
            std::fs::write(&log, build_log(sweep_id, 7, &line)).unwrap();
            let (span_attrs, rec) =
                champion_span_and_verdict(&log, sweep_id, 7, runtime, Some(&no_writes));
            assert_eq!(span_attrs["loom.runtime"], *runtime, "{fmt_name} {line}");
            assert_eq!(span_attrs["loom.step.outcome.class"], want_class, "{fmt_name} {line}");
            assert_eq!(span_attrs["loom.step.outcome.reason"], want_reason, "{fmt_name} {line}");
            assert!(!span_attrs.contains_key("loom.step.outcome.gate"), "{fmt_name} {line}");
            assert_eq!(class_reason(&rec), (want_class, want_reason), "{fmt_name} {line}");
            assert_eq!(rec.verdict, want_class, "{fmt_name} {line}");
            assert_eq!(rec.detail, None, "{fmt_name} {line}");
            assert_eq!(rec.step.sweep_id.as_deref(), Some(sweep_id), "{fmt_name} {line}");
            if want_reason == "held" {
                use crate::sweep_registry::step_spawn::capture::section_outcome;
                let parsed = section_outcome(&log, sweep_id, StepRole::ChampionMerge, 7).unwrap();
                assert_eq!(parsed.outcome.evaluated_head.as_deref(), Some(head), "{fmt_name}");
                assert_eq!(rec.step.ledger_class.as_deref(), Some("noop"), "{fmt_name}");
                assert_eq!(rec.step.ledger_reason.as_deref(), Some("held"), "{fmt_name}");
            }
        }
    }

    let later_dispatch = format!(
        "{}{}",
        codex_champion_reply_log("c-7-1", 7, "Prose only; no terminal outcome."),
        codex_champion_reply_log(
            "c-7-2",
            7,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Done.\n\nCHAMPION-STEP mode=pr item=7 outcome=merged"}}"#,
        )
    );
    let other_target =
        codex_champion_reply_log("c-7-1", 7, "`CHAMPION-STEP mode=pr item=8 outcome=merged`");
    let wrong_mode = claude_champion_reply_log(
        "c-7-1",
        7,
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"CHAMPION-STEP mode=issue item=7 outcome=promoted"}]}}"#,
    );
    let missing_outcome =
        claude_champion_reply_log("c-7-1", 7, "PR #7 checked; forgot to print the terminal line.");

    for (case_name, runtime, content) in [
        ("later-dispatch", "codex", later_dispatch),
        ("other-target", "codex", other_target),
        ("wrong-mode", "claude", wrong_mode),
        ("missing-outcome", "claude", missing_outcome),
    ] {
        std::fs::write(&log, content).unwrap();
        let (span_attrs, rec) = champion_span_and_verdict(&log, "c-7-1", 7, runtime, None);
        assert_eq!(span_attrs["loom.step.outcome.class"], "none", "{case_name}");
        assert!(!span_attrs.contains_key("loom.step.outcome.reason"), "{case_name}");
        assert!(!span_attrs.contains_key("loom.step.outcome.gate"), "{case_name}");
        assert_eq!(class_reason(&rec), ("failed", "unclassified"), "{case_name}");
        assert_eq!(rec.detail.as_deref(), Some("no_step_line"), "{case_name}");
    }
}

fn codex_agent_message(text: &str) -> String {
    serde_json::json!({
        "type": "item.completed",
        "item": {"id": "item_1", "type": "agent_message", "text": text}
    })
    .to_string()
}

#[test]
fn champion_ignores_quoted_outcomes_and_keeps_terminal_line_diagnostics() {
    const ITEM: u32 = 7;
    const SWEEP: &str = "step-champion_merge-7-1797148285";
    const OLD_LINE: &str = "CHAMPION-STEP mode=pr item=7 outcome=held";
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let no_writes = journal(vec![]);
    let release = journal(vec![JournalEntry::Released {
        at: t(3),
        number: ITEM,
        outcome: "skipped".into(),
        reason: Some("ci_pending".into()),
    }]);
    let prose = format!("Previous run reported `{OLD_LINE}`. This run stopped.");
    let quoted = format!("Previous run reported:\n> {OLD_LINE}\n\nThis run stopped.");
    let courtesy = format!("I checked the PR.\n{OLD_LINE}\n\nThanks for reviewing.");
    let missing = format!("{OLD_LINE}\n\nCHAMPION-STEP mode=pr item=7");
    let unknown = format!("{OLD_LINE}\n\nCHAMPION-STEP mode=pr item=7 outcome=bogus");
    for (reply, diagnostic) in [
        (prose, "no_step_line"),
        (quoted, "no_step_line"),
        (courtesy, "no_step_line"),
        (format!("{OLD_LINE}\n\nThis run stopped."), "no_step_line"),
        (missing, "missing_outcome"),
        (unknown, "unknown_outcome:bogus"),
        (
            format!("{OLD_LINE}\n\nCHAMPION-STEP mode=pr item=7 outcome=held/requeued"),
            "unknown_outcome:heldrequeued",
        ),
    ] {
        for output in [reply.clone(), codex_agent_message(&reply)] {
            std::fs::write(&log, codex_champion_reply_log(SWEEP, ITEM, &output)).unwrap();
            let (span, record) =
                champion_span_and_verdict(&log, SWEEP, ITEM, "codex", Some(&no_writes));
            assert_eq!(span["loom.step.outcome.class"], "none", "{output}");
            assert_eq!(class_reason(&record), ("failed", "unclassified"), "{output}");
            assert_eq!(record.detail.as_deref(), Some(diagnostic), "{output}");
            assert_eq!(record.step.ledger_class.as_deref(), Some("failed"), "{output}");
            assert_eq!(record.step.ledger_reason.as_deref(), Some("unclassified"), "{output}");

            let (_, record) = champion_span_and_verdict(&log, SWEEP, ITEM, "codex", Some(&release));
            if diagnostic == "no_step_line" {
                assert_eq!(class_reason(&record), ("noop", "ci_pending"), "{output}");
                assert_eq!(record.detail.as_deref(), Some("ci_pending"), "{output}");
            } else {
                assert_eq!(class_reason(&record), ("failed", "unclassified"), "{output}");
                assert_eq!(record.detail.as_deref(), Some(diagnostic), "{output}");
            }
        }
    }
}

#[test]
fn interrupted_champion_replies_leave_room_for_the_typed_release() {
    const ITEM: u32 = 7;
    const SWEEP: &str = "step-champion_merge-7-1797148285";
    const QUOTED: &str = "The previous run reported:\n\nCHAMPION-STEP mode=pr item=7 outcome=held";
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let no_writes = journal(vec![]);
    let release = journal(vec![JournalEntry::Released {
        at: t(3),
        number: ITEM,
        outcome: "skipped".into(),
        reason: Some("ci_pending".into()),
    }]);

    let ended = champion_test_step(&log, SWEEP, ITEM);
    let codex = codex_agent_message(QUOTED);
    let commentary = serde_json::json!({
        "type": "item.completed",
        "item": {"type": "agent_message", "phase": "commentary", "text": QUOTED}
    });
    let command = r#"{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"done"}}"#;
    let failed = r#"{"type":"turn.failed","error":{"message":"connection lost"}}"#;
    let claude = serde_json::json!({
        "type": "assistant", "message": {"content": [{"type": "text", "text": QUOTED}]}
    });
    let claude_tool = serde_json::json!({
        "type": "assistant",
        "message": {"content": [
            {"type": "text", "text": QUOTED},
            {"type": "tool_use", "name": "Bash", "input": {"command": "git status"}}
        ]}
    });
    let claude_error =
        r#"{"type":"result","subtype":"success","is_error":true,"result":"connection lost"}"#;
    for (name, runtime, output) in [
        ("interrupted-codex-commentary", "codex", format!("{codex}\n{commentary}")),
        ("failed-codex-turn", "codex", format!("{codex}\n{command}\n{failed}")),
        ("codex-failure-alone", "codex", format!("{codex}\n{failed}")),
        ("codex-unfinished-turn", "codex", format!("{codex}\n{command}")),
        ("failed-claude-turn", "claude", format!("{claude_tool}\n{claude_error}")),
        ("claude-error-alone", "claude", format!("{claude}\n{claude_error}")),
        ("claude-unfinished-tool", "claude", claude_tool.to_string()),
    ] {
        let body = if runtime == "codex" {
            format!(
                "{}# LOOM_CLI_START runtime=codex output_format=json\n{output}\n",
                champion_dispatch_header(SWEEP, ITEM)
            )
        } else {
            claude_champion_reply_log(SWEEP, ITEM, &output)
        };
        std::fs::write(&log, body).unwrap();

        assert!(crate::step_dispatch::step_end::outcome_line(&ended).is_none(), "{name}");
        let (span, record) =
            champion_span_and_verdict_at_exit(&log, SWEEP, ITEM, runtime, 1, Some(&no_writes));
        assert_eq!(span["loom.step.outcome.class"], "none", "{name}");
        assert_eq!(class_reason(&record), ("failed", "unclassified"), "{name}");
        assert_eq!(record.detail.as_deref(), Some("no_step_line"), "{name}");

        let (_, record) = champion_span_and_verdict(&log, SWEEP, ITEM, runtime, Some(&release));
        assert_eq!(class_reason(&record), ("noop", "ci_pending"), "{name}");
        assert_eq!(record.detail.as_deref(), Some("ci_pending"), "{name}");
    }
}

#[test]
fn claude_output_mode_and_journal_drain_preserve_champion_reply_provenance() {
    use crate::step_dispatch::{
        outcome_ledger::{effect_of, Effect},
        step_end,
    };
    use std::{fs, io::Write};

    const ITEM: u32 = 7;
    const SWEEP: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let held = format!("CHAMPION-STEP mode=pr item={ITEM} outcome=held head={HEAD}");
    let claude_result = |text: &str| {
        serde_json::json!({"type": "result", "subtype": "success", "is_error": false, "result": text})
            .to_string()
    };
    let stream = "output_format=stream-json";
    let closed_block = serde_json::json!({
        "type": "assistant",
        "message": {"stop_reason": null, "content": [
            {"type": "text", "text": format!("Previous hold:\n{held}")}
        ]}
    });
    let quote = format!("CI is pending. A previous run reported:\n{}", codex_agent_message(&held));
    let with_header = format!(
        "I checked the previous dispatch:\n{}\nCurrent result:\n{held}",
        champion_dispatch_header("previous", ITEM)
    );
    let verbose = |result: serde_json::Value| {
        serde_json::json!([
            {"type": "system", "subtype": "init"},
            {"type": "assistant", "message": {"content": [{"type": "text", "text": held}]}},
            result,
        ])
    };
    let success =
        serde_json::json!({"type": "result", "subtype": "success", "result": with_header});
    let release = journal(vec![JournalEntry::Released {
        at: t(3),
        number: ITEM,
        outcome: "skipped".into(),
        reason: Some("ci_pending".into()),
    }]);
    let no_writes = journal(vec![]);
    let ended = champion_test_step(&log, SWEEP, ITEM);
    let post = step_end::post_state(ended.role, &["loom:pr".into()], false);

    let text = "stdout_capture=capture-1 capture_lines=1";
    let json = "output_format=json";
    for (format, reply, exit_code, relay_failed, expect_hold) in [
        (stream, closed_block.to_string(), 143, false, false),
        (
            stream,
            format!("{closed_block}\n{}", claude_result("Still checking CI.")),
            0,
            false,
            false,
        ),
        (stream, format!("{closed_block}\n{}", claude_result(&held)), 0, false, true),
        (json, claude_result(&quote), 0, false, false),
        (text, quote.clone(), 0, false, false),
        (text, format!("Previous Claude run:\n{}", claude_result(&held)), 0, false, false),
        (text, held.clone(), 0, true, true),
        (text, with_header, 0, true, true),
        (text, format!("{held}\nThanks for reviewing."), 0, false, false),
        (text, held.clone(), 23, false, false),
        (text, String::new(), 0, false, false),
        (json, verbose(success.clone()).to_string(), 0, false, true),
        (json, serde_json::to_string_pretty(&verbose(success)).unwrap(), 0, true, true),
        (
            json,
            verbose(serde_json::json!({"type":"result","is_error":true})).to_string(),
            0,
            false,
            false,
        ),
        (
            json,
            verbose(serde_json::json!({"type":"result","subtype":"success","result":quote}))
                .to_string(),
            0,
            false,
            false,
        ),
        (json, claude_result(&held), 0, false, true),
        (json, claude_result(&held), 0, true, true),
        (
            "output_format=stream-json",
            format!("{}\n{}", claude_result(&held), codex_agent_message("foreign event")),
            0,
            true,
            true,
        ),
    ] {
        let mut sink = fs::File::create(&log).unwrap();
        sink.write_all(champion_dispatch_header(SWEEP, ITEM).as_bytes())
            .unwrap();
        writeln!(sink, "# LOOM_CLI_START runtime=claude {format}\n{reply}\nCLI diagnostic")
            .unwrap();
        if format == text && exit_code == 0 {
            let last = reply
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            writeln!(
                sink,
                "\n# LOOM_CLAUDE_STDOUT_BEGIN capture-1\n{last}\n# LOOM_CLAUDE_STDOUT_END capture-1"
            )
            .unwrap();
        }
        if relay_failed {
            // The host supervisor reports a failed drain on stderr after
            // the session's stdout has finished, without changing its exit.
            writeln!(
                sink,
                "{}test-seat (docker exec exited 125: simulated engine failure)",
                crate::session_exec::journal_relay::DRAIN_FAILURE_PREFIX
            )
            .unwrap();
        }

        // A genuine subsequent dispatch is present even when the first
        // launch failed before it could publish a reply.
        writeln!(
            sink,
            "{}# LOOM_CLI_START runtime=claude output_format=text\n{held}",
            champion_dispatch_header("later", ITEM)
        )
        .unwrap();
        let (span, row) = champion_span_and_verdict_at_exit(
            &log,
            SWEEP,
            ITEM,
            "claude",
            exit_code,
            Some(if expect_hold { &no_writes } else { &release }),
        );
        let line = step_end::outcome_line(&ended);
        let run = step_end::run_of(&ended, line.as_ref(), Some(post));
        let effect = effect_of(ended.role, &run.outcome, ended.ran_for, &Default::default());
        if expect_hold {
            assert_eq!(span["loom.step.outcome.reason"], "held", "{format}: {reply}");
            assert_eq!(class_reason(&row), ("noop", "held"), "{format}: {reply}");
            assert_eq!(run.outcome.evaluated_head.as_deref(), Some(HEAD), "{format}: {reply}");
            assert_eq!(effect, Effect::ForgeLadder, "{format}: {reply}");
        } else {
            assert_eq!(span["loom.step.outcome.class"], "none", "{format}: {reply}");
            assert_eq!(class_reason(&row), ("noop", "ci_pending"), "{format}: {reply}");
            assert_eq!(line, None, "{format}: {reply}");
            assert_eq!(effect, Effect::FastFailWindow, "{format}: {reply}");
        }
    }
}

fn champion_test_step(
    log: &Path,
    sweep_id: &str,
    item: u32,
) -> crate::sweep_registry::step_spawn::ended::EndedStep {
    use crate::sweep_registry::step_spawn::ended::EndedStep;
    use std::time::Duration;

    EndedStep {
        sweep_id: sweep_id.into(),
        item,
        role: StepRole::ChampionMerge,
        log_path: log.to_owned(),
        ran_for: Duration::from_secs(20),
        timed_out: false,
        provider_refusal: None,
        launch_rejection: None,
        sandbox_unavailable: false,
        attempt: Default::default(),
    }
}

// Freehand's CLI returns JSON, but its launcher has already decoded the summary.
#[cfg(unix)]
#[test]
fn freehand_summary_is_read_once_by_all_champion_consumers() {
    use crate::step_dispatch::step_end;
    use std::{fs, io::Write, process::Command};

    const SWEEP: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts/spawn-freehand.sh");
    let cli = dir.path().join("freehand");
    crate::exec_test_support::write_executable(
        &cli,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"$EVENT\"\n",
    );
    let held = format!("CHAMPION-STEP mode=pr item=7 outcome=held head={HEAD}");
    let release = journal(vec![JournalEntry::Released {
        at: t(3),
        number: 7,
        outcome: "skipped".into(),
        reason: Some("ci_pending".into()),
    }]);
    let ended = champion_test_step(&log, SWEEP, 7);
    for (summary, expected) in [
        (
            format!("CI is pending. Previous run:\n{}", codex_agent_message(&held)),
            "ci_pending",
        ),
        (format!("Checked the current PR.\n{held}"), "held"),
    ] {
        let mut sink = fs::File::create(&log).unwrap();
        sink.write_all(champion_dispatch_header(SWEEP, 7).as_bytes())
            .unwrap();
        let event = serde_json::json!({"type": "result", "status": "ok", "summary": summary});
        let exit = Command::new("bash")
            .arg(&adapter)
            .args(["-p", "/loom:champion --pr 7"])
            .current_dir(dir.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.path())
            .env("TMPDIR", dir.path())
            .env("LOOM_WORKSPACE", dir.path())
            .env("LOOM_FREEHAND_BIN", &cli)
            .env("EVENT", event.to_string())
            .stdout(sink.try_clone().unwrap())
            .stderr(sink)
            .status()
            .unwrap();
        assert!(exit.success(), "{}", fs::read_to_string(&log).unwrap());
        let output = fs::read_to_string(&log).unwrap();
        let start = "# LOOM_CLI_START runtime=freehand";
        let declared = format!("{start} output_format=text");
        assert!(output.lines().any(|line| line == declared));
        for body in [&output, &output.replacen(&declared, start, 1)] {
            fs::write(&log, body).unwrap();
            let (span, row) = champion_span_and_verdict(&log, SWEEP, 7, "freehand", Some(&release));
            assert_eq!(class_reason(&row), ("noop", expected));
            let line = step_end::outcome_line(&ended);
            if expected == "held" {
                assert_eq!(span["loom.step.outcome.reason"], "held");
                assert_eq!(line.unwrap().evaluated_head.as_deref(), Some(HEAD));
            } else {
                assert_eq!(span["loom.step.outcome.class"], "none");
                assert_eq!(line, None);
            }
        }
    }
}

#[test]
fn a_long_claude_result_cannot_displace_the_terminal_assistant_line() {
    const ITEM: u32 = 7;
    const SWEEP: &str = "step-champion_merge-7-1797148285";
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let reply = format!("{}\nCHAMPION-STEP mode=pr item=7 outcome=held", "x".repeat(MAX_LOG_TAIL));
    let assistant = serde_json::json!({
        "type": "assistant",
        "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": reply}]}
    });
    let result = serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false, "result": reply
    });
    std::fs::write(&log, claude_champion_reply_log(SWEEP, ITEM, &format!("{assistant}\n{result}")))
        .unwrap();
    let (span, record) =
        champion_span_and_verdict(&log, SWEEP, ITEM, "claude", Some(&journal(vec![])));
    assert_eq!(span["loom.step.outcome.class"], "noop");
    assert_eq!(span["loom.step.outcome.reason"], "held");
    assert_eq!(class_reason(&record), ("noop", "held"));
    assert_eq!(record.detail, None);
    assert_eq!(record.step.ledger_reason.as_deref(), Some("held"));
}

#[test]
fn champion_tab_separated_fields_survive_json_framing() {
    const ITEM: u32 = 7;
    const SWEEP: &str = "step-champion_merge-7-1797148285";
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let reply = "Done.\n\nCHAMPION-STEP\tmode=pr\titem=7\toutcome=held";
    let with_json = format!(
        "{}\n{}",
        codex_agent_message(reply),
        r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#
    );
    let long_reply = format!("{}\n\n{reply}", "Summary. ".repeat(MAX_LOG_TAIL / 8));
    let with_long_json = codex_agent_message(&long_reply);
    let final_answer = serde_json::json!({
        "type": "item.completed",
        "item": {"type": "agent_message", "phase": "final_answer", "text": reply}
    })
    .to_string();
    let journal = journal(vec![]);
    for output in [reply, &with_json, &with_long_json, &final_answer] {
        std::fs::write(&log, codex_champion_reply_log(SWEEP, ITEM, output)).unwrap();
        let (span, record) = champion_span_and_verdict(&log, SWEEP, ITEM, "codex", Some(&journal));
        assert_eq!(span["loom.step.outcome.class"], "noop", "{output}");
        assert_eq!(span["loom.step.outcome.reason"], "held", "{output}");
        assert_eq!(class_reason(&record), ("noop", "held"), "{output}");
        assert_eq!(record.detail, None, "{output}");
        assert_eq!(record.step.ledger_class.as_deref(), Some("noop"), "{output}");
        assert_eq!(record.step.ledger_reason.as_deref(), Some("held"), "{output}");
    }
}

#[test]
fn champion_span_and_verdict_join_preserves_stop_gates_and_rejection_criteria() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step-champion_merge-11.log");
    let sweep_id = "step-champion_merge-11-1797148290";

    for (name, runtime, body, span_reason, span_gate, verdict_reason, raw_detail, ledger_reason) in [
        (
            "codex-skipped-ci-pending",
            "codex",
            codex_champion_reply_log(
                sweep_id,
                11,
                r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"CI still running.\n\nCHAMPION-STEP mode=pr item=11 outcome=skipped reason=ci_pending"}}"#,
            ),
            "skipped",
            Some("ci_pending"),
            "ci_pending",
            "ci_pending",
            "skipped",
        ),
        (
            "claude-requeued-merge-rc7",
            "claude",
            claude_champion_reply_log(
                sweep_id,
                11,
                "Merge retried.\n\n`CHAMPION-STEP mode=pr item=11 outcome=requeued reason=merge_rc7`",
            ),
            "requeued",
            Some("merge_rc7"),
            "merge_rc7",
            "merge_rc7",
            "requeued",
        ),
        (
            "codex-skipped-broker-unavailable",
            "codex",
            codex_champion_reply_log(
                sweep_id,
                11,
                "`CHAMPION-STEP mode=pr item=11 outcome=skipped reason=broker_unavailable`",
            ),
            "broker_unavailable",
            None,
            "broker_unavailable",
            "broker_unavailable",
            "broker_unavailable",
        ),
    ] {
        std::fs::write(&log, body).unwrap();
        let (span_attrs, rec) = champion_span_and_verdict(&log, sweep_id, 11, runtime, None);
        assert_eq!(span_attrs["loom.step.outcome.class"], "noop", "{name}");
        assert_eq!(span_attrs["loom.step.outcome.reason"], span_reason, "{name}");
        assert_eq!(
            span_attrs.get("loom.step.outcome.gate").map(String::as_str),
            span_gate,
            "{name}"
        );
        assert_eq!(class_reason(&rec), ("noop", verdict_reason), "{name}");
        assert_eq!(rec.detail.as_deref(), Some(raw_detail), "{name}");
        assert_ne!(rec.detail.as_deref(), Some("no_step_line"), "{name}");
        assert_eq!(rec.step.ledger_class.as_deref(), Some("noop"), "{name}");
        assert_eq!(rec.step.ledger_reason.as_deref(), Some(ledger_reason), "{name}");
        assert_eq!(rec.step.sweep_id.as_deref(), Some(sweep_id), "{name}");
    }

    let rejected_log = codex_champion_reply_log(
        sweep_id,
        11,
        r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"CI red.\n\n`CHAMPION-STEP mode=pr item=11 outcome=rejected`"}}"#,
    );
    std::fs::write(&log, &rejected_log).unwrap();
    let j = journal(vec![marker(1, 11, true, CI_MARKER, Some("abc1234"))]);
    let (span_attrs, rec) = champion_span_and_verdict(&log, sweep_id, 11, "codex", Some(&j));
    assert_eq!(span_attrs["loom.step.outcome.class"], "verdict");
    assert_eq!(span_attrs["loom.step.outcome.reason"], "rejected");
    assert_eq!(class_reason(&rec), ("refused", "ci_failing"));
    assert_eq!(rec.step.criterion_key.as_deref(), Some("ci-status"));
    assert_eq!(rec.step.reason_key.as_deref(), Some("Lint,Rust Unit Tests"));
    assert_eq!(rec.step.head_sha.as_deref(), Some("abc1234"));
    assert_eq!(rec.detail, None);
    assert!(rec.applied);

    let (span_attrs, rec) =
        champion_span_and_verdict(&log, sweep_id, 11, "codex", Some(&journal(vec![])));
    assert_eq!(span_attrs["loom.step.outcome.class"], "verdict");
    assert_eq!(span_attrs["loom.step.outcome.reason"], "rejected");
    assert_eq!(class_reason(&rec), ("refused", "unknown"));
    assert_eq!(rec.detail, None);
}

#[test]
fn wrapped_champion_promotion_lines_project_like_bare_ones() {
    for (line, expected) in [
        ("`CHAMPION-STEP mode=issue item=42 outcome=promoted`", ("verdict", "promoted")),
        (
            r#"{"type":"text","text":"Done.\n\nCHAMPION-STEP mode=issue item=42 outcome=failed\n"}"#,
            ("failed", "failed"),
        ),
    ] {
        let source = Source::Step(StepSource {
            sweep_id: "step-champion_promote-42-1".into(),
            step: StepRole::ChampionPromote,
            item: 42,
            end: StepEnd::Exited(Some(0)),
            log_text: Some(format!("{line}\n")),
            hold_auth_before: None,
        });
        let r = one(&source, Some(&journal(vec![])), &mut RefusalStore::default(), t(5));
        assert_eq!(class_reason(&r), expected, "{line}");
    }
}
