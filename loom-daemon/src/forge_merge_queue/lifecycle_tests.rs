//! State-machine tests for the queue lifecycle (#10256, Phase B2).
//!
//! The fake forge models what matters about GitHub: a queued entry merges
//! only if the required `loom/merge-authorization` check — evaluated by
//! [`authorize_check`] against the forge's *current* state — succeeds at
//! that moment. Assertions are on whether the PR **merged**, not on whether a
//! dequeue was attempted.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::{Cell, RefCell};

use chrono::{DateTime, Duration, TimeZone, Utc};

use super::authz::{
    evaluate, AuthzDecision, CheckConclusion, DenyReason, HandoffError, REQUIRED_CHECK_CONTEXT,
};
use super::events::{EventKind, EventSink, FileEventSink, MemoryEventSink, QueueEvent};
use super::forge::{
    latest_approval_at, read_facts, GroupRun, KeptSetStop, LifecycleForge, PrSnapshot,
    RemovalEvent, TrustedComment,
};
use super::grants::{latest_record, GrantRecord};
use super::group_authz::{StatusApi, StatusState};
use super::lifecycle::*;
use super::lifecycle_cli::{render_handoff, render_reconciled, EXIT_QUEUED};
use super::mode::MergeMode;
use super::ops::*;
use super::removal::{classify, RemovalKind};

const GROUP_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";
const SHA1: &str = "0123456789abcdef0123456789abcdef01234567";
const SHA2: &str = "fedcba9876543210fedcba9876543210fedcba98";
const PR: u32 = 7;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 6, 10, 0, 0).unwrap()
}

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn verdict(sha: &str) -> String {
    format!("Approved.\n<!-- loom:verdict-sha sha={sha} verdict=approved -->")
}

type KeptGate = Box<dyn Fn(&str) -> Result<String, KeptSetStop>>;

struct Gh {
    head: RefCell<String>,
    state: Cell<PrState>,
    labels: RefCell<Vec<String>>,
    comments: RefCell<Vec<String>>,
    /// Creation time of each comment, parallel to `comments`; `None` when
    /// the forge gave none (#17709).
    comment_times: RefCell<Vec<Option<String>>>,
    /// What `post_comment` stamps on what it posts.
    clock: Cell<DateTime<Utc>>,
    /// Only the dated comment listing is unreadable.
    times_down: Cell<bool>,
    queued: RefCell<Option<String>>,
    check: RefCell<Option<CheckConclusion>>,
    removals: RefCell<Vec<RemovalEvent>>,
    group_runs: RefCell<Result<Vec<GroupRun>, String>>,
    comments_down: Cell<bool>,
    issue_cleanups: Cell<u32>,
    dequeue_fails: Cell<bool>,
    /// Latest `loom/merge-authorization` status per commit.
    head_status: RefCell<std::collections::HashMap<String, StatusState>>,
    status_fails: Cell<bool>,
    cannot_post: Cell<bool>,
    /// Pushed to the head the instant the enqueue mutation arrives.
    push_during_enqueue: RefCell<Option<String>>,
    calls: Cell<u32>,
    /// GitHub's `headCommit` for a queued entry can be the merge-group commit.
    entry_reports_group_commit: Cell<bool>,
    /// Whether the protected-file gate holds the PR (#17672).
    kept_set: RefCell<Result<bool, String>>,
    /// The real gate over another fake PR, instead of `kept_set` (#18107).
    kept_gate: RefCell<Option<KeptGate>>,
    decision_comment_fails: Cell<bool>,
}

impl Gh {
    fn new() -> Self {
        Self {
            head: RefCell::new(SHA1.into()),
            state: Cell::new(PrState::Open),
            labels: RefCell::new(vec!["loom:pr".into()]),
            comments: RefCell::new(vec![verdict(SHA1)]),
            comment_times: RefCell::new(vec![Some(ts(t0()))]),
            clock: Cell::new(t0()),
            times_down: Cell::new(false),
            queued: RefCell::new(None),
            check: RefCell::new(None),
            removals: RefCell::new(Vec::new()),
            group_runs: RefCell::new(Ok(Vec::new())),
            comments_down: Cell::new(false),
            issue_cleanups: Cell::new(0),
            dequeue_fails: Cell::new(false),
            head_status: RefCell::new(std::collections::HashMap::new()),
            status_fails: Cell::new(false),
            cannot_post: Cell::new(false),
            push_during_enqueue: RefCell::new(None),
            calls: Cell::new(0),
            entry_reports_group_commit: Cell::new(false),
            kept_set: RefCell::new(Ok(false)),
            kept_gate: RefCell::new(None),
            decision_comment_fails: Cell::new(false),
        }
    }
    fn tick(&self) {
        self.calls.set(self.calls.get() + 1);
    }
    fn add_label(&self, l: &str) {
        self.labels.borrow_mut().push(l.into());
    }
    fn drop_label(&self, l: &str) {
        self.labels.borrow_mut().retain(|x| x != l);
    }
    fn has_label(&self, l: &str) -> bool {
        self.labels.borrow().iter().any(|x| x == l)
    }
    /// A trusted comment the forge created at `at` (`None`: no time given).
    fn add_comment(&self, body: String, at: Option<DateTime<Utc>>) {
        self.comments.borrow_mut().push(body);
        self.comment_times.borrow_mut().push(at.map(ts));
    }
    /// The bodies of the comments carrying `needle`.
    fn find(&self, needle: &str) -> Vec<String> {
        self.comments
            .borrow()
            .iter()
            .filter(|c| c.contains(needle))
            .cloned()
            .collect()
    }
    /// GitHub evaluates the required check on the merge group.
    fn run_check(&self) {
        let h = self.queued.borrow().clone();
        if let Some(h) = h {
            *self.check.borrow_mut() = Some(authorize_check(self, PR, &h, t0()));
        }
    }
    /// GitHub merges an entry only on a passing required check.
    fn try_merge(&self) -> bool {
        let ok = self.queued.borrow().is_some()
            && matches!(&*self.check.borrow(), Some(CheckConclusion::Success));
        if ok {
            self.state.set(PrState::Merged);
            *self.queued.borrow_mut() = None;
        }
        ok
    }
    /// Check then merge, as GitHub does once the other checks are green.
    fn github_merge(&self) -> bool {
        self.run_check();
        self.try_merge()
    }
    fn github_drops(&self, reason: Option<&str>, at: DateTime<Utc>) {
        *self.queued.borrow_mut() = None;
        *self.check.borrow_mut() = None;
        self.removals.borrow_mut().push(RemovalEvent {
            reason: reason.map(str::to_string),
            created_at: ts(at),
            before_commit: Some(GROUP_SHA.into()),
        });
    }
    fn count(&self, needle: &str) -> usize {
        self.comments
            .borrow()
            .iter()
            .filter(|c| c.contains(needle))
            .count()
    }
}

impl QueueApi for Gh {
    fn status(&self, pr: u32) -> Result<PrQueueStatus, QueueError> {
        self.tick();
        Ok(PrQueueStatus {
            number: pr,
            node_id: "PR_node".into(),
            state: self.state.get(),
            head_oid: self.head.borrow().clone(),
            entry: self.queued.borrow().clone().map(|h| QueueEntry {
                state: "AWAITING_CHECKS".into(),
                position: Some(1),
                head_oid: Some(if self.entry_reports_group_commit.get() {
                    GROUP_SHA.into()
                } else {
                    h
                }),
            }),
        })
    }
    fn enqueue(&self, _pr: u32, _n: &str, expected: &str) -> Result<EnqueueAck, QueueError> {
        self.tick();
        if let Some(new) = self.push_during_enqueue.borrow_mut().take() {
            *self.head.borrow_mut() = new;
        }
        if !self.head.borrow().eq_ignore_ascii_case(expected) {
            return Err(QueueError::HeadMismatch {
                pr: PR,
                approved: expected.into(),
                actual: None,
            });
        }
        // GitHub only enqueues a PR whose required check is green on its head.
        if self.head_status.borrow().get(expected) != Some(&StatusState::Success) {
            return Err(QueueError::Forge {
                detail: format!("Required status check \"{REQUIRED_CHECK_CONTEXT}\" is expected"),
            });
        }
        *self.queued.borrow_mut() = Some(expected.into());
        Ok(EnqueueAck::Enqueued { position: Some(1) })
    }
    fn dequeue(&self, _pr: u32, _n: &str) -> Result<DequeueAck, QueueError> {
        self.tick();
        if self.dequeue_fails.get() {
            return Err(QueueError::Forge {
                detail: "502".into(),
            });
        }
        *self.queued.borrow_mut() = None;
        Ok(DequeueAck::Dequeued)
    }
}

impl StatusApi for Gh {
    fn post_status(&self, commit: &str, state: StatusState, _d: &str) -> Result<(), String> {
        self.tick();
        if self.status_fails.get() {
            return Err("HTTP 503".into());
        }
        self.head_status.borrow_mut().insert(commit.into(), state);
        Ok(())
    }
    fn can_post_statuses(&self) -> Result<(), String> {
        if self.cannot_post.get() {
            return Err("installation has `statuses: read`".into());
        }
        Ok(())
    }
}

impl LifecycleForge for Gh {
    fn snapshot(&self, pr: u32) -> Result<PrSnapshot, String> {
        self.tick();
        Ok(PrSnapshot {
            number: pr,
            state: self.state.get(),
            head_sha: self.head.borrow().clone(),
            labels: self.labels.borrow().clone(),
            merged_at: (self.state.get() == PrState::Merged)
                .then(|| ts(t0() + Duration::minutes(30))),
        })
    }
    fn trusted_comments(&self, _pr: u32) -> Result<Vec<String>, String> {
        self.tick();
        if self.comments_down.get() {
            return Err("HTTP 502".into());
        }
        Ok(self.comments.borrow().clone())
    }
    fn trusted_comments_dated(&self, _pr: u32) -> Result<Vec<TrustedComment>, String> {
        self.tick();
        if self.comments_down.get() || self.times_down.get() {
            return Err("HTTP 502".into());
        }
        let times = self.comment_times.borrow();
        Ok(self
            .comments
            .borrow()
            .iter()
            .enumerate()
            .map(|(i, body)| TrustedComment {
                body: body.clone(),
                created_at: times.get(i).cloned().flatten(),
            })
            .collect())
    }
    fn post_comment(&self, _pr: u32, body: &str) -> Result<(), String> {
        self.tick();
        if self.comments_down.get()
            || self.decision_comment_fails.get() && body.contains("loom:merge-decision")
        {
            return Err("HTTP 502".into());
        }
        self.add_comment(body.into(), Some(self.clock.get()));
        Ok(())
    }
    fn edit_labels(&self, _pr: u32, add: &[&str], remove: &[&str]) -> Result<(), String> {
        self.tick();
        for l in remove {
            self.drop_label(l);
        }
        for l in add {
            self.add_label(l);
        }
        Ok(())
    }
    fn confirmed_merge_issue_claims(&self, _pr: u32) -> Result<(), String> {
        self.issue_cleanups.set(self.issue_cleanups.get() + 1);
        Ok(())
    }
    fn removals(&self, _pr: u32) -> Result<Vec<RemovalEvent>, String> {
        self.tick();
        Ok(self.removals.borrow().clone())
    }
    fn group_check_runs(&self, _commit: &str) -> Result<Vec<GroupRun>, String> {
        self.tick();
        self.group_runs.borrow().clone()
    }
    fn kept_set_held(&self, _pr: u32, _head: &str) -> Result<bool, String> {
        self.kept_set.borrow().clone()
    }
    fn kept_set_handoff(&self, _pr: u32, head: &str) -> Result<String, KeptSetStop> {
        if let Some(gate) = self.kept_gate.borrow().as_ref() {
            return gate(head);
        }
        if self.head.borrow().as_str() != head {
            return Err(KeptSetStop::HeadMoved(self.head.borrow().clone()));
        }
        match self.kept_set.borrow().clone() {
            Ok(false) => Ok(format!("<!-- loom:merge-decision head={head} kept-set=none -->")),
            Ok(true) => {
                self.add_label("loom:blocked");
                Err(KeptSetStop::Held("protected files".into()))
            }
            Err(e) => Err(KeptSetStop::Unavailable(e)),
        }
    }
}

fn ctx<'a>(gh: &'a Gh, ev: &'a dyn EventSink, mode: MergeMode, at: DateTime<Utc>) -> Ctx<'a> {
    Ctx {
        mode,
        execution_enabled: true,
        queue: gh,
        forge: gh,
        statuses: gh,
        events: ev,
        now: at,
    }
}

fn required_ok() -> Result<Vec<String>, String> {
    Ok(vec!["Daemon Checks".into(), REQUIRED_CHECK_CONTEXT.into()])
}

fn hand(gh: &Gh, ev: &dyn EventSink) -> Result<EnqueueOutcome, HandoffFailure> {
    handoff(&ctx(gh, ev, MergeMode::Queue, t0()), PR, SHA1, &required_ok)
}

fn kinds(ev: &MemoryEventSink) -> Vec<EventKind> {
    ev.all().iter().map(|e| e.kind).collect()
}

// ---------------------------------------------------------------- happy path

#[test]
fn enqueue_is_not_merge_and_merge_is_confirmed_once() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    assert!(matches!(hand(&gh, &ev), Ok(EnqueueOutcome::Enqueued { .. })));
    // Handed off: queued, NOT merged, only an `enqueued` record.
    assert_eq!(gh.state.get(), PrState::Open);
    assert_eq!(kinds(&ev), vec![EventKind::Enqueued]);
    assert_eq!(ev.pending().unwrap(), vec![PR]);
    assert_eq!(gh.issue_cleanups.get(), 0);
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(5));
    assert!(matches!(reconcile_pr(&c, PR), Reconciled::StillQueued { .. }));

    assert!(gh.github_merge());
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(40));
    assert_eq!(
        reconcile_pr(&c, PR),
        Reconciled::Merged {
            recorded: true,
            after_revocation: false
        }
    );
    let merged = ev
        .all()
        .into_iter()
        .find(|e| e.kind == EventKind::Merged)
        .unwrap();
    assert_eq!(merged.enqueue_to_event_secs, Some(30 * 60));
    assert!(ev.pending().unwrap().is_empty());
    // Duplicate event / second pass: no second record.
    assert_eq!(
        reconcile_pr(&c, PR),
        Reconciled::Merged {
            recorded: false,
            after_revocation: false
        }
    );
    assert_eq!(kinds(&ev), vec![EventKind::Enqueued, EventKind::Merged]);
    assert_eq!(gh.issue_cleanups.get(), 1, "only the first confirmed merge cleans issues");
}

// ---------------------------------------------------- protected files (#17672)

#[test]
fn a_held_protected_file_pr_is_refused_before_any_grant() {
    for (held, blocked) in [(Ok(true), true), (Err("HTTP 502".to_string()), false)] {
        let (gh, ev) = (Gh::new(), MemoryEventSink::default());
        *gh.kept_set.borrow_mut() = held;
        let refused = hand(&gh, &ev);
        assert!(matches!(refused, Err(HandoffFailure::KeptSet(_))));
        assert_eq!(
            super::lifecycle_cli::render_handoff(PR, SHA1, &refused).stdout[0],
            format!(
                "LOOM-MERGE-QUEUE-REFUSED pr={PR} reason={}",
                if blocked {
                    "kept_set"
                } else {
                    "kept_set_unavailable"
                }
            )
        );
        assert!(gh.queued.borrow().is_none());
        assert!(kinds(&ev).is_empty());
        assert!(gh.head_status.borrow().is_empty(), "no authorization was posted");
        // The hold is recorded for a refusal, never for a failed read.
        assert_eq!(gh.has_label("loom:blocked"), blocked);
        // The required check denies on its own, whatever enqueued the PR.
        let denied = match read_facts(&gh, PR).map(|f| evaluate(&f, SHA1)).unwrap() {
            AuthzDecision::Denied(why) => why,
            AuthzDecision::Authorized => Vec::new(),
        };
        let expected = if blocked {
            DenyReason::KeptSetHeld
        } else {
            DenyReason::Undeterminable("protected files")
        };
        assert!(denied.contains(&expected), "{denied:?}");
    }
}

#[test]
fn a_queued_merge_records_its_decision_once() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    let decisions = |gh: &Gh| {
        gh.comments
            .borrow()
            .iter()
            .filter(|c| c.contains("loom:merge-decision"))
            .count()
    };
    hand(&gh, &ev).unwrap();
    assert_eq!(decisions(&gh), 1);
    assert!(matches!(hand(&gh, &ev), Ok(EnqueueOutcome::AlreadyQueued { .. })));
    assert_eq!(decisions(&gh), 1);
}

#[test]
fn an_existing_queue_entry_records_a_new_grant_once() {
    for comment_fails in [false, true] {
        let (gh, ev) = (Gh::new(), MemoryEventSink::default());
        hand(&gh, &ev).unwrap();
        *gh.head.borrow_mut() = SHA2.into();
        *gh.queued.borrow_mut() = Some(SHA2.into());
        gh.add_comment(verdict(SHA2), Some(t0()));
        gh.decision_comment_fails.set(comment_fails);
        let mut missing = None;
        let c = ctx(&gh, &ev, MergeMode::Queue, t0());
        let handoff = handoff_noting(&c, PR, SHA2, &required_ok, &mut missing);
        assert!(matches!(handoff, Ok(EnqueueOutcome::AlreadyQueued { .. })), "{handoff:?}");
        assert_eq!(missing.is_some(), comment_fails);
        assert!(super::lifecycle::handoff(&c, PR, SHA2, &required_ok).is_ok());
        assert_eq!(
            gh.count(&format!("loom:merge-decision head={SHA2}")),
            usize::from(!comment_fails)
        );
    }
}

#[test]
fn a_moved_handoff_head_requests_a_refresh_without_recording_a_hold() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    *gh.head.borrow_mut() = SHA2.into();
    let result = hand(&gh, &ev);
    assert!(matches!(result, Err(HandoffFailure::KeptSet(KeptSetStop::HeadMoved(_)))));
    let report = render_handoff(PR, SHA1, &result);
    assert_eq!(report.stdout[0], format!("LOOM-MERGE-QUEUE-REFUSED pr={PR} reason=head_moved"));
    assert!(!gh.has_label("loom:blocked"));
    assert!(gh.head_status.borrow().is_empty());
}

#[test]
fn a_merge_group_head_on_the_entry_does_not_revoke_a_same_head_grant() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.entry_reports_group_commit.set(true);
    hand(&gh, &ev).unwrap();
    let r = reconcile_pr(&ctx(&gh, &ev, MergeMode::Queue, t0()), PR);
    assert!(matches!(r, Reconciled::StillQueued { .. }), "{r:?}");
    assert_eq!(gh.count("loom:merge-queue-revoke"), 0);
    assert!(gh.queued.borrow().is_some(), "still queued");
    assert!(matches!(hand(&gh, &ev), Ok(EnqueueOutcome::AlreadyQueued { .. })));
}

#[test]
fn a_moved_head_after_the_grant_is_still_revoked_withdrawing_the_status() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.entry_reports_group_commit.set(true);
    hand(&gh, &ev).unwrap();
    *gh.head.borrow_mut() = SHA2.into();
    let r = reconcile_pr(&ctx(&gh, &ev, MergeMode::Queue, t0()), PR);
    assert!(matches!(r, Reconciled::Continue(Some(_))), "{r:?}");
    assert_eq!(gh.count("loom:merge-queue-revoke"), 1);
    assert!(gh.queued.borrow().is_none(), "dequeued");
    assert_eq!(
        gh.head_status.borrow().get(SHA1),
        Some(&StatusState::Failure),
        "no success status beside a revoked grant"
    );
}

/// A forge whose enqueue loses a race to a concurrent enqueue of the same head.
struct Racing<'a>(&'a Gh);

impl QueueApi for Racing<'_> {
    fn status(&self, pr: u32) -> Result<PrQueueStatus, QueueError> {
        self.0.status(pr)
    }
    fn enqueue(&self, pr: u32, n: &str, expected: &str) -> Result<EnqueueAck, QueueError> {
        self.0.enqueue(pr, n, expected)?;
        Ok(EnqueueAck::AlreadyQueued)
    }
    fn dequeue(&self, pr: u32, n: &str) -> Result<DequeueAck, QueueError> {
        self.0.dequeue(pr, n)
    }
}

#[test]
fn direct_enqueue_of_a_queued_same_head_pr_ignores_the_group_commit() {
    let gh = Gh::new();
    gh.entry_reports_group_commit.set(true);
    *gh.queued.borrow_mut() = Some(SHA1.into());
    assert!(matches!(enqueue(&gh, PR, SHA1), Ok(EnqueueOutcome::AlreadyQueued { .. })));
}

#[test]
fn direct_enqueue_of_a_queued_moved_head_pr_is_queued_at_other_head() {
    let gh = Gh::new();
    gh.entry_reports_group_commit.set(true);
    *gh.queued.borrow_mut() = Some(SHA1.into());
    *gh.head.borrow_mut() = SHA2.into();
    match enqueue(&gh, PR, SHA1) {
        Err(QueueError::QueuedAtOtherHead { queued, .. }) => assert_eq!(queued, SHA2),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_enqueue_race_branch_ignores_the_group_commit() {
    let gh = Gh::new();
    gh.entry_reports_group_commit.set(true);
    gh.head_status
        .borrow_mut()
        .insert(SHA1.into(), StatusState::Success);
    assert!(matches!(
        enqueue(&Racing(&gh), PR, SHA1),
        Ok(EnqueueOutcome::AlreadyQueued { .. })
    ));
}

#[test]
fn the_enqueue_race_branch_still_flags_a_moved_head_and_a_vanished_entry() {
    let gh = Gh::new();
    gh.head_status
        .borrow_mut()
        .insert(SHA1.into(), StatusState::Success);
    struct Moves<'a>(&'a Gh);
    impl QueueApi for Moves<'_> {
        fn status(&self, pr: u32) -> Result<PrQueueStatus, QueueError> {
            self.0.status(pr)
        }
        fn enqueue(&self, pr: u32, n: &str, e: &str) -> Result<EnqueueAck, QueueError> {
            self.0.enqueue(pr, n, e)?;
            *self.0.head.borrow_mut() = SHA2.into();
            Ok(EnqueueAck::AlreadyQueued)
        }
        fn dequeue(&self, pr: u32, n: &str) -> Result<DequeueAck, QueueError> {
            self.0.dequeue(pr, n)
        }
    }
    assert!(matches!(
        enqueue(&Moves(&gh), PR, SHA1),
        Err(QueueError::QueuedAtOtherHead { .. })
    ));
    struct Vanishes<'a>(&'a Gh);
    impl QueueApi for Vanishes<'_> {
        fn status(&self, pr: u32) -> Result<PrQueueStatus, QueueError> {
            self.0.status(pr)
        }
        fn enqueue(&self, _: u32, _: &str, _: &str) -> Result<EnqueueAck, QueueError> {
            Ok(EnqueueAck::AlreadyQueued)
        }
        fn dequeue(&self, pr: u32, n: &str) -> Result<DequeueAck, QueueError> {
            self.0.dequeue(pr, n)
        }
    }
    let gh2 = Gh::new();
    assert!(matches!(enqueue(&Vanishes(&gh2), PR, SHA1), Err(QueueError::Forge { .. })));
}

#[test]
fn handoff_is_idempotent_for_a_queued_head() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    assert!(matches!(hand(&gh, &ev), Ok(EnqueueOutcome::AlreadyQueued { .. })));
    assert_eq!(gh.count("loom:merge-queue-grant"), 1, "no second grant");
    assert_eq!(kinds(&ev), vec![EventKind::Enqueued], "no duplicate telemetry");
}

#[test]
fn credential_that_cannot_post_statuses_leaves_a_queued_pr_alone() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.cannot_post.set(true);
    gh.status_fails.set(true);
    let before = gh.count("loom:merge-queue-grant");
    assert!(matches!(hand(&gh, &ev), Ok(EnqueueOutcome::AlreadyQueued { .. })));
    assert!(gh.queued.borrow().is_some(), "still queued");
    assert_eq!(gh.count("loom:merge-queue-grant"), before, "no revoke, no re-grant");
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(5));
    assert!(matches!(reconcile_pr(&c, PR), Reconciled::StillQueued { .. }));
    assert_eq!(kinds(&ev), vec![EventKind::Enqueued]);
}

#[test]
fn credential_that_cannot_post_statuses_is_refused_with_the_permission_named() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.cannot_post.set(true);
    let e = hand(&gh, &ev).unwrap_err();
    let text = e.to_string();
    assert!(
        text.contains("WRITER_CANNOT_POST_STATUSES") && text.contains("statuses"),
        "{text}"
    );
    assert_eq!(gh.count("loom:merge-queue-grant"), 0, "nothing granted");
    assert!(gh.queued.borrow().is_none());
}

// ------------------------------------------------------- direct mode / gates

#[test]
fn direct_mode_makes_no_forge_call_anywhere() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    let c = ctx(&gh, &ev, MergeMode::Direct, t0());
    assert_eq!(reconcile_pr(&c, PR), Reconciled::Direct);
    assert!(sweep(&c).unwrap().is_empty());
    let called = Cell::new(false);
    let r = handoff(&c, PR, SHA1, &|| {
        called.set(true);
        required_ok()
    });
    assert_eq!(r, Err(HandoffFailure::Gate(QueueError::NotQueueMode)));
    assert_eq!(gh.calls.get(), 0);
    assert!(!called.get(), "no ruleset read in direct mode");
}

#[test]
fn dormant_build_refuses_before_any_call() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    let mut c = ctx(&gh, &ev, MergeMode::Queue, t0());
    c.execution_enabled = false;
    let r = handoff(&c, PR, SHA1, &required_ok);
    assert_eq!(r, Err(HandoffFailure::Gate(QueueError::ExecutionDormant)));
    assert_eq!(gh.calls.get(), 0);
    assert_eq!(render_handoff(PR, SHA1, &r).code, 4);
}

#[test]
fn refuses_when_the_ruleset_does_not_require_the_authorization_check() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    let c = ctx(&gh, &ev, MergeMode::Queue, t0());
    let r = handoff(&c, PR, SHA1, &|| Ok(vec!["Daemon Checks".into()]));
    assert!(matches!(r, Err(HandoffFailure::AuthzCheckNotRequired { .. })));
    assert!(gh.queued.borrow().is_none());
    assert_eq!(gh.count("loom:merge-queue-grant"), 0);
    let r = handoff(&c, PR, SHA1, &|| Err("rate limited".into()));
    assert!(matches!(r, Err(HandoffFailure::Preflight(_))));
    assert_eq!(render_handoff(PR, SHA1, &r).code, 3);
}

// --------------------------------------------------------------- revocation

#[test]
fn revocation_before_enqueue_writes_nothing_and_cannot_merge() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.add_label("loom:reviewing");
    assert!(matches!(hand(&gh, &ev), Err(HandoffFailure::Authz(HandoffError::Denied(_)))));
    assert_eq!(gh.count("loom:merge-queue-grant"), 0);
    // Even a hand-enqueue by a human cannot pass the check without a grant.
    *gh.queued.borrow_mut() = Some(SHA1.into());
    assert!(!gh.github_merge());
}

#[test]
fn missing_verdict_marker_denies() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.comments.borrow_mut().clear();
    assert!(matches!(hand(&gh, &ev), Err(HandoffFailure::Authz(HandoffError::Denied(_)))));
}

#[test]
fn head_race_during_enqueue_rolls_back_and_cannot_merge() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    *gh.push_during_enqueue.borrow_mut() = Some(SHA2.into());
    let r = hand(&gh, &ev);
    assert!(matches!(
        r,
        Err(HandoffFailure::Authz(HandoffError::Enqueue(QueueError::HeadMismatch { .. })))
    ));
    let rec = latest_record(&gh.comments.borrow(), PR);
    assert!(matches!(rec, GrantRecord::Revoked { .. }), "grant rolled back: {rec:?}");
    *gh.queued.borrow_mut() = Some(SHA2.into());
    assert!(!gh.github_merge(), "new head has no grant");
}

#[test]
fn external_hold_while_checks_complete_blocks_the_merge() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    // A human adds a hold; Loom is not running. Checks then complete.
    gh.add_label("loom:operator");
    assert!(!gh.github_merge());
    // Within one tick the daemon dequeues and records the revocation.
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(2));
    assert!(matches!(reconcile_pr(&c, PR), Reconciled::Continue(Some(_))));
    assert!(gh.queued.borrow().is_none());
    assert_eq!(kinds(&ev), vec![EventKind::Enqueued, EventKind::Removed]);
}

#[test]
fn each_external_change_blocks_without_loom() {
    type Change = fn(&Gh);
    let changes: [(&str, Change); 5] = [
        ("label removed", |g| g.drop_label("loom:pr")),
        ("review claim", |g| g.add_label("loom:reviewing")),
        ("contradiction", |g| g.add_label("loom:changes-requested")),
        ("hold", |g| g.add_label("loom:blocked")),
        ("head push", |g| *g.head.borrow_mut() = SHA2.into()),
    ];
    for (what, change) in changes {
        let (gh, ev) = (Gh::new(), MemoryEventSink::default());
        hand(&gh, &ev).unwrap();
        change(&gh);
        assert!(!gh.github_merge(), "{what} must block the merge");
    }
}

#[test]
fn loom_transition_revokes_before_and_survives_a_failed_dequeue() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.dequeue_fails.set(true);
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
    let groups = Groups::new(Ok(vec![]));
    let rev = revoke_for_transition_groups(&c, &groups, PR, "stale-verdict").unwrap();
    assert!(rev.revocation.dequeue.is_err());
    assert!(rev.safe_to_transition(), "grant revoke confirmed");
    assert!(group_transition_line(&rev).contains("dequeue not confirmed"));
    // Still queued (dequeue failed), and still cannot merge.
    assert!(gh.queued.borrow().is_some());
    assert!(!gh.github_merge());
}

#[test]
fn duplicate_revocation_events_post_and_record_once() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
    let groups = Groups::new(Ok(vec![]));
    for _ in 0..3 {
        assert!(revoke_for_transition_groups(&c, &groups, PR, "stale-verdict")
            .unwrap()
            .safe_to_transition());
    }
    assert_eq!(gh.count("loom:merge-queue-revoke"), 1);
    assert_eq!(kinds(&ev), vec![EventKind::Enqueued, EventKind::Removed]);
}

// ---------------------------------------------------------------- outages

#[test]
fn outage_blocks_the_merge_and_reconcile_fails_closed() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.comments_down.set(true);
    assert!(!gh.github_merge(), "an unreadable grant store fails the check");
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
    let r = reconcile_pr(&c, PR);
    assert!(matches!(r, Reconciled::Undetermined(_)));
    assert_eq!(render_reconciled(PR, &r).code, 3);
    // A Loom transition during the outage cannot confirm the revoke, but the
    // dequeue still lands, so the transition may proceed.
    let groups = Groups::new(Ok(vec![]));
    let rev = revoke_for_transition_groups(&c, &groups, PR, "stale-verdict").unwrap();
    assert!(rev.revocation.grant_revoked.is_err());
    assert!(rev.safe_to_transition());
    assert!(gh.queued.borrow().is_none());
}

#[test]
fn restart_neither_loses_nor_duplicates_state() {
    let dir = tempfile::tempdir().unwrap();
    let gh = Gh::new();
    {
        let ev = FileEventSink::for_root(dir.path());
        handoff(&ctx(&gh, &ev, MergeMode::Queue, t0()), PR, SHA1, &required_ok).unwrap();
    }
    // "Daemon down": GitHub merges in the meantime.
    assert!(gh.github_merge());
    {
        // A fresh sink = a restarted daemon; the grant lives on the forge.
        let ev = FileEventSink::for_root(dir.path());
        assert_eq!(ev.pending().unwrap(), vec![PR]);
        let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(1));
        let rows = sweep(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].1, Reconciled::Merged { .. }));
        assert!(ev.pending().unwrap().is_empty());
    }
    // A second restart sees the same event again: no duplicate record.
    let ev = FileEventSink::for_root(dir.path());
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(2));
    assert_eq!(
        reconcile_pr(&c, PR),
        Reconciled::Merged {
            recorded: false,
            after_revocation: false
        }
    );
    let log =
        std::fs::read_to_string(dir.path().join(".loom/logs/merge-queue-events.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 2, "{log}");
}

// ------------------------------------------------------------------ drops

fn drop_with(reason: Option<&str>) -> (Gh, MemoryEventSink, Reconciled) {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.github_drops(reason, t0() + Duration::minutes(3));
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(4));
    let r = reconcile_pr(&c, PR);
    (gh, ev, r)
}

#[test]
fn conflict_drop_routes_to_doctor_with_the_verbatim_reason() {
    let (gh, ev, r) = drop_with(Some("Merge conflict with the base branch"));
    assert!(matches!(
        r,
        Reconciled::Dropped {
            kind: RemovalKind::Conflict,
            route_error: None,
            ..
        }
    ));
    assert_eq!(render_reconciled(PR, &r).code, EXIT_QUEUED);
    assert!(!gh.has_label("loom:pr") && gh.has_label("loom:changes-requested"));
    assert_eq!(gh.count("\"Merge conflict with the base branch\""), 1);
    let removed: Vec<QueueEvent> = ev
        .all()
        .into_iter()
        .filter(|e| e.kind == EventKind::Removed)
        .collect();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].reason.as_deref(), Some("conflict"));
    assert_eq!(removed[0].enqueue_to_event_secs, Some(4 * 60));
    // The next pass does not re-route or re-comment.
    gh.add_label("loom:pr");
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(9));
    assert_eq!(reconcile_pr(&c, PR), Reconciled::Continue(None));
    assert_eq!(gh.count("loom:merge-queue-revoke"), 1);
}

#[test]
fn hold_caused_group_failure_is_a_hold_not_a_doctor_route() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.comments.borrow_mut().push(format!(
        "<!-- champion:merge-risk-hold -->\nheld\n<!-- champion:hold-state head={SHA1} -->"
    ));
    gh.github_drops(
        Some("Required status check \"Daemon Checks\" failed"),
        t0() + Duration::minutes(3),
    );
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(4));
    let r = reconcile_pr(&c, PR);
    assert!(matches!(
        r,
        Reconciled::Dropped {
            kind: RemovalKind::HumanHold,
            route_error: None,
            ..
        }
    ));
    assert!(gh.has_label("loom:pr") && !gh.has_label("loom:changes-requested"));
}

#[test]
fn check_failure_and_timeout_use_their_existing_routes() {
    let (gh, _, r) = drop_with(Some("Required status check \"Daemon Checks\" failed"));
    assert!(matches!(
        r,
        Reconciled::Dropped {
            kind: RemovalKind::CheckFailure,
            ..
        }
    ));
    assert!(gh.has_label("loom:changes-requested"));
    let (gh, _, r) = drop_with(Some("Timed out waiting for status checks"));
    assert!(matches!(
        r,
        Reconciled::Dropped {
            kind: RemovalKind::Timeout,
            ..
        }
    ));
    assert!(gh.has_label("loom:pr"), "timeout re-queues next pass");
    // Re-handoff after a timeout is a new generation.
    let ev = MemoryEventSink::default();
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(10));
    assert!(handoff(&c, PR, SHA1, &required_ok).is_ok());
    assert_eq!(gh.count("loom:merge-queue-grant"), 2);
}

// ------------------------------------------------- dropped-infra (#12573)

const FAILED_CHECKS: &str = "Required status check \"Daemon Checks\" failed";

fn run(name: &str, conclusion: &str, failed_steps: u32) -> GroupRun {
    GroupRun {
        name: name.into(),
        conclusion: Some(conclusion.into()),
        failed_steps,
    }
}

fn infra_drop(runs: Result<Vec<GroupRun>, String>) -> (Gh, MemoryEventSink, Reconciled) {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    *gh.group_runs.borrow_mut() = runs;
    hand(&gh, &ev).unwrap();
    gh.github_drops(Some(FAILED_CHECKS), t0() + Duration::minutes(3));
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(4));
    let r = reconcile_pr(&c, PR);
    (gh, ev, r)
}

fn is_kind(r: &Reconciled, want: RemovalKind) -> bool {
    matches!(r, Reconciled::Dropped { kind, .. } if *kind == want)
}

#[test]
fn a_cancelled_group_job_is_dropped_infra_and_keeps_the_labels() {
    let (gh, _, r) = infra_drop(Ok(vec![run("ci", "success", 0), run("test", "cancelled", 0)]));
    assert!(is_kind(&r, RemovalKind::DroppedInfra), "{r:?}");
    assert!(gh.has_label("loom:pr") && !gh.has_label("loom:changes-requested"));
    assert_eq!(gh.count("reason=dropped-infra"), 1);
    assert_eq!(render_reconciled(PR, &r).code, EXIT_QUEUED);
}

#[test]
fn a_real_test_failure_still_routes_to_doctor() {
    let (gh, _, r) = infra_drop(Ok(vec![run("test", "failure", 1)]));
    assert!(is_kind(&r, RemovalKind::CheckFailure), "{r:?}");
    assert!(gh.has_label("loom:changes-requested") && !gh.has_label("loom:pr"));
}

#[test]
fn a_mixed_infra_and_real_failure_routes_to_doctor() {
    let (_, _, r) = infra_drop(Ok(vec![run("a", "cancelled", 0), run("b", "failure", 2)]));
    assert!(is_kind(&r, RemovalKind::CheckFailure), "{r:?}");
}

#[test]
fn a_cancelled_job_with_a_failed_step_is_a_real_failure() {
    let (_, _, r) = infra_drop(Ok(vec![run("test", "timed_out", 1)]));
    assert!(is_kind(&r, RemovalKind::CheckFailure), "{r:?}");
}

#[test]
fn an_unreadable_empty_or_unfinished_check_set_fails_closed() {
    for runs in [
        Err("HTTP 403".to_string()),
        Ok(Vec::new()),
        Ok(vec![run("ci", "success", 0)]),
        Ok(vec![GroupRun {
            name: "t".into(),
            conclusion: None,
            failed_steps: 0,
        }]),
    ] {
        let (gh, _, r) = infra_drop(runs.clone());
        assert!(is_kind(&r, RemovalKind::CheckFailure), "{runs:?} → {r:?}");
        assert!(gh.has_label("loom:changes-requested"));
    }
}

#[test]
fn a_drop_without_a_group_commit_is_not_infra() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    *gh.group_runs.borrow_mut() = Ok(vec![run("t", "cancelled", 0)]);
    hand(&gh, &ev).unwrap();
    gh.github_drops(Some(FAILED_CHECKS), t0() + Duration::minutes(3));
    gh.removals.borrow_mut()[0].before_commit = None;
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(4));
    assert!(is_kind(&reconcile_pr(&c, PR), RemovalKind::CheckFailure));
}

#[test]
fn a_second_infra_drop_on_the_same_head_falls_back_to_doctor() {
    let (gh, ev, r) = infra_drop(Ok(vec![run("t", "cancelled", 0)]));
    assert!(is_kind(&r, RemovalKind::DroppedInfra));
    // Champion re-enqueues at the same head; GitHub drops it again.
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(10));
    assert!(handoff(&c, PR, SHA1, &required_ok).is_ok());
    gh.github_drops(Some(FAILED_CHECKS), t0() + Duration::minutes(13));
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(14));
    let r = reconcile_pr(&c, PR);
    assert!(is_kind(&r, RemovalKind::CheckFailure), "{r:?}");
    assert!(gh.has_label("loom:changes-requested") && !gh.has_label("loom:pr"));
}

#[test]
fn unknown_or_missing_reason_is_reported_unknown_not_guessed() {
    for reason in [
        None,
        Some(""),
        Some("The merge commit could not be created"),
    ] {
        let (gh, _, r) = drop_with(reason);
        assert!(
            matches!(
                r,
                Reconciled::Dropped {
                    kind: RemovalKind::Unknown,
                    ..
                }
            ),
            "{reason:?} → {r:?}"
        );
        assert!(gh.has_label("loom:operator"));
        assert!(gh.has_label("loom:pr"), "no Doctor route on a guess");
        assert_eq!(gh.count("Classified as **unknown**"), 1);
    }
}

#[test]
fn a_removal_older_than_the_grant_is_not_this_drop() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.removals.borrow_mut().push(RemovalEvent {
        reason: Some("Merge conflict".into()),
        created_at: ts(t0() - Duration::hours(1)),
        before_commit: None,
    });
    hand(&gh, &ev).unwrap();
    *gh.queued.borrow_mut() = None; // entry vanished with no new removal event
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
    assert!(matches!(reconcile_pr(&c, PR), Reconciled::Continue(Some(_))));
    assert!(gh.has_label("loom:pr"), "an old conflict is not re-routed");
    assert!(matches!(
        latest_record(&gh.comments.borrow(), PR),
        GrantRecord::Revoked { ref reason, .. } if reason == "no-queue-entry"
    ));
}

// --------------------------------------------- stale removals (#17709)

const CONFLICT: &str = "merge_conflict";

/// A grant at `SHA1`, dropped by GitHub for `reason` at `t0()+3m`, with the
/// fix pushed as `SHA2` before Loom gets to the removal.
fn moved_head_drop(reason: &str) -> (Gh, MemoryEventSink) {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.github_drops(Some(reason), t0() + Duration::minutes(3));
    *gh.head.borrow_mut() = SHA2.into();
    (gh, ev)
}

fn revoke_comments(gh: &Gh) -> Vec<String> {
    gh.find("loom:merge-queue-revoke")
}

#[test]
fn a_late_removal_for_an_earlier_head_keeps_the_new_heads_approval() {
    for reason in [CONFLICT, FAILED_CHECKS] {
        let (gh, ev) = moved_head_drop(reason);
        gh.add_comment(verdict(SHA2), Some(t0() + Duration::minutes(31)));
        let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(1));
        let r = reconcile_pr(&c, PR);
        assert!(matches!(r, Reconciled::Continue(Some(_))), "{reason:?}: {r:?}");
        let rep = render_reconciled(PR, &r);
        assert_eq!(rep.code, 0);
        assert!(
            rep.stdout[0].starts_with("LOOM-MERGE-QUEUE-CONTINUE"),
            "the verdict `step` hands off on: {:?}",
            rep.stdout
        );
        assert_eq!(*gh.labels.borrow(), vec!["loom:pr".to_string()], "{reason:?}");
        let revoke = revoke_comments(&gh);
        assert_eq!(revoke.len(), 1, "{reason:?}");
        assert!(
            revoke[0].contains(&format!("earlier head (`{SHA1}`)"))
                && revoke[0].contains(&format!("current head (`{SHA2}`)"))
                && revoke[0].contains("labels are unchanged"),
            "{}",
            revoke[0]
        );
        assert!(!revoke[0].contains("Doctor"), "{}", revoke[0]);
        assert_eq!(revoke[0].matches("Classified as").count(), 1);
        // No longer pending for that grant: a second pass posts nothing.
        assert_eq!(kinds(&ev), vec![EventKind::Enqueued, EventKind::Removed]);
        assert!(ev.pending().unwrap().is_empty());
        let posted = gh.comments.borrow().len();
        assert_eq!(reconcile_pr(&c, PR), Reconciled::Continue(None));
        assert_eq!(gh.comments.borrow().len(), posted);
        assert_eq!(*gh.labels.borrow(), vec!["loom:pr".to_string()]);
        // On CONTINUE, `step` hands the new head off in the same call.
        let out = handoff(&c, PR, SHA2, &required_ok);
        assert!(matches!(out, Ok(EnqueueOutcome::Enqueued { .. })), "{reason:?}: {out:?}");
        assert_eq!(gh.queued.borrow().as_deref(), Some(SHA2));
        assert_eq!(gh.count("loom:merge-queue-grant"), 2, "a fresh grant, not the old one");
    }
}

#[test]
fn a_late_removal_for_an_earlier_head_leaves_a_head_awaiting_review_alone() {
    let (gh, ev) = moved_head_drop(CONFLICT);
    // The staleness pass already swapped the approval for a review request.
    *gh.labels.borrow_mut() = vec!["loom:review-requested".into()];
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(1));
    assert!(matches!(reconcile_pr(&c, PR), Reconciled::Continue(Some(_))));
    assert_eq!(*gh.labels.borrow(), vec!["loom:review-requested".to_string()]);
    assert_eq!(revoke_comments(&gh).len(), 1);
}

#[test]
fn a_same_head_removal_approved_again_after_it_leaves_the_labels_alone() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.github_drops(Some(CONFLICT), t0() + Duration::minutes(3));
    gh.add_comment(verdict(SHA1), Some(t0() + Duration::minutes(50)));
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(1));
    assert!(matches!(reconcile_pr(&c, PR), Reconciled::Continue(Some(_))));
    assert!(gh.has_label("loom:pr") && !gh.has_label("loom:changes-requested"));
    let revoke = revoke_comments(&gh);
    assert_eq!(revoke.len(), 1);
    let approved_at = ts(t0() + Duration::minutes(50));
    assert!(
        revoke[0].contains(&format!("approved again at {approved_at}"))
            && revoke[0].contains("labels are unchanged"),
        "{}",
        revoke[0]
    );
    assert!(!revoke[0].contains("Doctor"), "{}", revoke[0]);
    assert_eq!(kinds(&ev), vec![EventKind::Enqueued, EventKind::Removed]);
    assert!(matches!(
        handoff(&c, PR, SHA1, &required_ok),
        Ok(EnqueueOutcome::Enqueued { .. })
    ));
}

#[test]
fn a_removal_with_only_an_older_approval_is_routed_as_today_for_every_kind() {
    let cases = [
        (CONFLICT, RemovalKind::Conflict),
        (FAILED_CHECKS, RemovalKind::CheckFailure),
        ("checks_timed_out", RemovalKind::Timeout),
        ("the head was updated", RemovalKind::HeadChanged),
        ("manual", RemovalKind::Manual),
        ("queue_cleared", RemovalKind::QueueCleared),
        ("some_new_token", RemovalKind::Unknown),
    ];
    for (reason, kind) in cases {
        // The fixture's approval was written at `t0`, before the removal.
        let (gh, ev, r) = drop_with(Some(reason));
        assert!(
            matches!(r, Reconciled::Dropped { kind: k, route_error: None, .. } if k == kind),
            "{reason:?}: {r:?}"
        );
        let route = super::removal::route(kind);
        for l in route.add {
            assert!(gh.has_label(l), "{reason:?}");
        }
        for l in route.remove {
            assert!(!gh.has_label(l), "{reason:?}");
        }
        let revoke = revoke_comments(&gh);
        assert_eq!(revoke.len(), 1, "{reason:?}");
        assert!(revoke[0].contains(route.handler), "{reason:?}: {}", revoke[0]);
        assert_eq!(kinds(&ev), vec![EventKind::Enqueued, EventKind::Removed]);
    }
}

#[test]
fn unreadable_approval_times_never_count_as_superseded() {
    let later = t0() + Duration::minutes(50);
    // The dated listing alone is unreadable.
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.github_drops(Some(CONFLICT), t0() + Duration::minutes(3));
    gh.add_comment(verdict(SHA1), Some(later));
    gh.times_down.set(true);
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(1));
    assert!(is_kind(&reconcile_pr(&c, PR), RemovalKind::Conflict));
    assert!(gh.has_label("loom:changes-requested") && !gh.has_label("loom:pr"));
    // The approval carries no forge creation time.
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.github_drops(Some(CONFLICT), t0() + Duration::minutes(3));
    gh.add_comment(verdict(SHA1), None);
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(1));
    assert!(is_kind(&reconcile_pr(&c, PR), RemovalKind::Conflict));
    assert!(gh.has_label("loom:changes-requested") && !gh.has_label("loom:pr"));
}

#[test]
fn an_unknown_removal_still_asks_a_human_after_a_head_move() {
    let (gh, ev) = moved_head_drop("some_new_token");
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::hours(1));
    assert!(is_kind(&reconcile_pr(&c, PR), RemovalKind::Unknown));
    assert!(gh.has_label("loom:operator"));
    assert_eq!(revoke_comments(&gh).len(), 1);
}

#[test]
fn the_newest_approval_of_the_head_is_dated_or_there_is_none() {
    let dated = |body: &str, at: Option<&str>| TrustedComment {
        body: body.into(),
        created_at: at.map(str::to_string),
    };
    let (older, newer) = (ts(t0()), ts(t0() + Duration::minutes(50)));
    // A 7-hex prefix names the head, as Judge writes it; an unmarked comment
    // in between is not an approval.
    let two = vec![
        dated(&verdict("0123456"), Some(&older)),
        dated("no marker here", Some(&newer)),
    ];
    assert_eq!(latest_approval_at(&two, SHA1), Some(t0()));
    assert_eq!(latest_approval_at(&two, SHA2), None);
    // The newest approval names another head: there is none for this one.
    let three = vec![
        two[0].clone(),
        two[1].clone(),
        dated(&verdict(SHA2), Some(&newer)),
    ];
    assert_eq!(latest_approval_at(&three, SHA1), None);
    assert_eq!(latest_approval_at(&three, SHA2), Some(t0() + Duration::minutes(50)));
    for none in [
        dated(&verdict(SHA1), None),
        dated(&verdict(SHA1), Some("yesterday")),
        dated(&verdict("012345"), Some(&newer)),
        dated(
            "<!-- loom:verdict-sha sha=0123456789abcdef0123456789abcdef01234567 \
             verdict=changes-requested -->",
            Some(&newer),
        ),
    ] {
        assert_eq!(latest_approval_at(&[none], SHA1), None);
    }
    assert_eq!(latest_approval_at(&[], SHA1), None);
}

#[test]
fn a_dated_listing_keeps_a_missing_creation_time_as_none() {
    use super::gh_lifecycle::parse_dated_comments;
    let dated = parse_dated_comments(vec![
        serde_json::json!({"body": "a", "created_at": "2026-10-06T10:00:00Z"}),
        serde_json::json!({"body": "b", "created_at": null}),
    ])
    .unwrap();
    assert_eq!(dated.len(), 2);
    assert_eq!(dated[0].body, "a");
    assert_eq!(dated[0].created_at.as_deref(), Some("2026-10-06T10:00:00Z"));
    assert_eq!(dated[1].created_at, None);
    assert!(parse_dated_comments(vec![serde_json::json!({"created_at": "x"})]).is_err());
}

// -------------------------------------------------------------- known gap

#[test]
fn known_gap_merge_after_revocation_is_flagged_in_telemetry() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    gh.run_check(); // passes
    gh.dequeue_fails.set(true);
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
    let groups = Groups::new(Ok(vec![]));
    let _ = revoke_for_transition_groups(&c, &groups, PR, "stale-verdict");
    assert!(gh.try_merge(), "pass-to-merge window: GitHub merges anyway");
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(2));
    assert!(matches!(
        reconcile_pr(&c, PR),
        Reconciled::Merged {
            after_revocation: true,
            ..
        }
    ));
    assert!(ev.all().iter().any(|e| e.merged_after_revocation));
    const { assert!(!super::authz::INVARIANT_FULLY_DEMONSTRATED) };
    const { assert!(super::QUEUE_EXECUTION_ENABLED) };
}

// ------------------------------------------------------------ pure pieces

#[test]
fn classify_is_conservative() {
    assert_eq!(classify(Some("merge conflict")), RemovalKind::Conflict);
    assert_eq!(classify(Some("A required check failed")), RemovalKind::CheckFailure);
    assert_eq!(classify(Some("timed out")), RemovalKind::Timeout);
    assert_eq!(classify(Some("the head was updated")), RemovalKind::HeadChanged);
    assert_eq!(classify(Some("dequeued by octocat")), RemovalKind::Unknown);
    assert_eq!(classify(Some("   ")), RemovalKind::Unknown);
    assert_eq!(classify(None), RemovalKind::Unknown);
}

#[test]
fn classify_matches_github_snake_case_tokens() {
    assert_eq!(classify(Some("checks_timed_out")), RemovalKind::Timeout);
    assert_eq!(classify(Some("Checks_Timed_Out")), RemovalKind::Timeout);
    assert_eq!(classify(Some("  checks_timed_out\n")), RemovalKind::Timeout);
    assert_eq!(classify(Some("failed_checks")), RemovalKind::CheckFailure);
    assert_eq!(classify(Some("merge_conflict")), RemovalKind::Conflict);
    assert_eq!(classify(Some("manual")), RemovalKind::Manual);
    assert_eq!(classify(Some(" Manual ")), RemovalKind::Manual);
    assert_eq!(classify(Some("manual removal by octocat")), RemovalKind::Unknown);
    assert_eq!(classify(Some("some_new_token")), RemovalKind::Unknown);
}

#[test]
fn classify_recognises_queue_cleared() {
    for t in ["queue_cleared", "Queue cleared", "  QUEUE_CLEARED\n"] {
        assert_eq!(classify(Some(t)), RemovalKind::QueueCleared, "{t:?}");
    }
    assert_eq!(classify(Some("queue_cleared_by_octocat")), RemovalKind::Unknown);
    assert_eq!(RemovalKind::QueueCleared.as_str(), "queue-cleared");
}

#[test]
fn queue_cleared_drop_keeps_loom_pr_and_does_not_page_the_operator() {
    let (gh, _, r) = drop_with(Some("queue_cleared"));
    assert!(matches!(
        r,
        Reconciled::Dropped {
            kind: RemovalKind::QueueCleared,
            route_error: None,
            ..
        }
    ));
    assert!(gh.has_label("loom:pr"), "loom:pr is kept");
    assert!(!gh.has_label("loom:operator"), "no operator hold");
    assert!(!gh.has_label("loom:changes-requested"));
    // Unrelated unknown text still pages the operator.
    let (gh, _, _) = drop_with(Some("some_new_token"));
    assert!(gh.has_label("loom:operator"));
}

#[test]
fn manual_removal_does_not_page_the_operator() {
    let r = super::removal::route(RemovalKind::Manual);
    assert!(r.add.is_empty() && r.remove.is_empty());
    assert_eq!(RemovalKind::Manual.as_str(), "manual");
    assert!(super::removal::drop_prose(RemovalKind::Manual, Some("manual"), None, None)
        .contains("**manual**"));
}

#[test]
fn markers_for_other_prs_are_ignored_and_newest_wins() {
    let b = vec![
        super::grants::grant_body(8, SHA1, 1, "2026-10-06T10:00:00Z"),
        super::grants::grant_body(PR, SHA1, 2, "2026-10-06T10:00:00Z"),
        super::grants::revoke_body(PR, 2, "stale-verdict", "2026-10-06T10:01:00Z", "x"),
        super::grants::grant_body(PR, SHA2, 3, "2026-10-06T10:02:00Z"),
    ];
    assert!(
        matches!(latest_record(&b, PR), GrantRecord::Live { ref sha, nonce: 3, .. } if sha == SHA2)
    );
    assert!(matches!(latest_record(&b[..3], PR), GrantRecord::Revoked { nonce: 2, .. }));
    assert_eq!(latest_record(&b[..1], PR), GrantRecord::None);
}

#[test]
fn file_sink_dedups_across_instances() {
    let dir = tempfile::tempdir().unwrap();
    let e = QueueEvent {
        kind: EventKind::Removed,
        pr: PR,
        nonce: 9,
        head: None,
        reason: Some("timeout".into()),
        raw_reason: None,
        enqueued_at: None,
        at: ts(t0()),
        enqueue_to_event_secs: None,
        merged_after_revocation: false,
    };
    assert!(FileEventSink::for_root(dir.path()).record(&e).unwrap());
    assert!(!FileEventSink::for_root(dir.path()).record(&e).unwrap());
}

#[test]
fn deny_reasons_name_the_check_failure() {
    let gh = Gh::new();
    match authorize_check(&gh, PR, SHA1, t0()) {
        CheckConclusion::Failure(why) => assert_eq!(why, vec![DenyReason::NoGrant]),
        CheckConclusion::Success => panic!("no grant must fail"),
    }
}

#[test]
fn parses_github_shapes() {
    let pr = r#"{"state":"closed","merged":true,"merged_at":"2026-10-06T11:00:00Z",
        "head":{"sha":"abc"},"labels":[{"name":"loom:pr"}]}"#;
    let s = super::gh_lifecycle::parse_snapshot(PR, pr).unwrap();
    assert_eq!(s.state, PrState::Merged);
    assert_eq!(s.labels, vec!["loom:pr".to_string()]);
    let tl = serde_json::json!({"data":{"repository":{"pullRequest":{"timelineItems":{"nodes":[
        {"reason":"merge conflict","createdAt":"2026-10-06T10:00:00Z"},
        {"reason":null,"createdAt":"2026-10-06T10:05:00Z"}]}}}}});
    let r = super::gh_lifecycle::parse_removals(&tl).unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[1].reason, None);
}

fn root_with_mode(mode: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::write(
        dir.path().join(".loom/config.json"),
        format!(r#"{{"champion":{{"mergeMode":"{mode}"}}}}"#),
    )
    .unwrap();
    dir
}

#[test]
fn revoke_for_root_is_silent_only_in_confirmed_direct_mode() {
    use super::gh_lifecycle::revoke_for_root;
    let gh = std::path::Path::new("/nonexistent/gh");
    let direct = root_with_mode("direct");
    assert!(revoke_for_root(gh, direct.path(), PR, "stale-verdict").is_none());
}

#[test]
fn revoke_for_root_reports_unresolved_state_instead_of_looking_direct() {
    use super::gh_lifecycle::revoke_for_root;
    let gh = std::path::Path::new("/nonexistent/gh");
    // Queue mode, but the repository cannot be resolved (no usable gh).
    let queue = root_with_mode("queue");
    let line = revoke_for_root(gh, queue.path(), PR, "stale-verdict").expect("must not be silent");
    assert!(line.contains("NOT confirmed"), "{line}");
    // An unreadable mode is unknown, not direct.
    let bad = root_with_mode("bogus");
    let line = revoke_for_root(gh, bad.path(), PR, "stale-verdict").expect("must not be silent");
    assert!(line.contains("NOT confirmed") && line.contains("merge mode"), "{line}");
}

struct FailingSink;
impl EventSink for FailingSink {
    fn record(&self, _ev: &QueueEvent) -> Result<bool, String> {
        Err("disk full".into())
    }
    fn pending(&self) -> Result<Vec<u32>, String> {
        Ok(Vec::new())
    }
}

#[test]
fn handoff_fails_closed_when_the_enqueued_record_cannot_be_written() {
    let gh = Gh::new();
    let r = hand(&gh, &FailingSink);
    match &r {
        Err(HandoffFailure::Telemetry { error, revoked }) => {
            assert!(error.contains("disk full"));
            assert!(revoked.safe_to_transition(), "grant must be revoked: {revoked:?}");
        }
        other => panic!("expected Telemetry failure, got {other:?}"),
    }
    assert!(r
        .as_ref()
        .unwrap_err()
        .to_string()
        .contains("TELEMETRY_UNRECORDED"));
    // The grant is revoked, so the live check denies a merge.
    assert!(!gh.github_merge(), "an unrecorded handoff must not be mergeable");
}

fn step_env(root: &std::path::Path, mode: MergeMode, gh: &str) -> super::Env {
    super::Env {
        forge: crate::forge_cmd::ForgeType::GitHub,
        gh: gh.to_string(),
        default_repo: None,
        mode: Ok(super::mode::ResolvedMergeMode {
            mode,
            source: super::mode::MergeModeSource::Default,
        }),
        execution_enabled: false,
        root: root.to_path_buf(),
    }
}

fn step_cmd() -> super::MergeQueueCmd {
    super::MergeQueueCmd::Step {
        pr: PR,
        approved_sha: SHA1.to_string(),
        repo: None,
    }
}

#[test]
fn step_in_direct_mode_prints_direct_and_touches_nothing() {
    let dir = root_with_mode("direct");
    let env = step_env(dir.path(), MergeMode::Direct, "/nonexistent/gh");
    let r = super::run(&step_cmd(), &env);
    assert_eq!(r.code, 0);
    assert_eq!(r.stdout, vec!["LOOM-MERGE-QUEUE-DIRECT".to_string()]);
}

#[test]
fn step_in_queue_mode_never_looks_direct_when_it_cannot_read_the_forge() {
    // The Champion merges directly only on the DIRECT sentinel; an unreadable
    // forge in queue mode must produce anything else.
    let dir = root_with_mode("queue");
    let env = step_env(dir.path(), MergeMode::Queue, "/nonexistent/gh");
    let r = super::run(&step_cmd(), &env);
    assert_ne!(r.code, 0, "{r:?}");
    assert!(
        r.stdout
            .first()
            .is_none_or(|l| !l.starts_with("LOOM-MERGE-QUEUE-DIRECT")),
        "{r:?}"
    );
}

// ------------------------------------------- group-aware transition (B5 seam)

use super::group_authz::{Member, MergeGroup};
use super::group_github::{group_transition_line, revoke_for_transition_groups, GroupForge};

/// Fake [`GroupForge`]: a fixed discovery result and a status write that can
/// be made to fail. Records every call so direct mode can assert none.
struct Groups {
    found: Result<Vec<MergeGroup>, String>,
    status_fails: bool,
    posted: RefCell<Vec<String>>,
    calls: Cell<u32>,
}

impl Groups {
    fn new(found: Result<Vec<MergeGroup>, String>) -> Self {
        Self {
            found,
            status_fails: false,
            posted: RefCell::new(Vec::new()),
            calls: Cell::new(0),
        }
    }
}

impl StatusApi for Groups {
    fn post_status(&self, commit: &str, state: StatusState, _d: &str) -> Result<(), String> {
        self.calls.set(self.calls.get() + 1);
        assert!(matches!(state, StatusState::Failure), "revocation only fails");
        if self.status_fails {
            return Err("HTTP 502".into());
        }
        self.posted.borrow_mut().push(commit.into());
        Ok(())
    }
}

impl GroupForge for Groups {
    fn groups(&self) -> Result<Vec<MergeGroup>, String> {
        self.calls.set(self.calls.get() + 1);
        self.found.clone()
    }
    fn latest_writer_status(&self, _c: &str) -> Result<Option<(StatusState, String)>, String> {
        Ok(None)
    }
}

fn group_with_pr() -> Vec<MergeGroup> {
    vec![MergeGroup {
        commit: SHA2.into(),
        members: vec![Member {
            pr: PR,
            head: SHA1.into(),
        }],
    }]
}

#[test]
fn group_transition_is_a_no_op_in_direct_mode() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    let groups = Groups::new(Ok(group_with_pr()));
    let c = ctx(&gh, &ev, MergeMode::Direct, t0());
    assert!(revoke_for_transition_groups(&c, &groups, PR, "stale-verdict").is_none());
    assert_eq!(gh.calls.get(), 0);
    assert_eq!(groups.calls.get(), 0, "no group read or status write");
}

#[test]
fn group_transition_refails_the_group_containing_the_pr() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    let groups = Groups::new(Ok(group_with_pr()));
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
    let rev = revoke_for_transition_groups(&c, &groups, PR, "stale-verdict").unwrap();
    assert!(rev.passed_checks_withdrawn());
    assert_eq!(
        *groups.posted.borrow(),
        vec![SHA2.to_string(), SHA1.to_string()],
        "the group commit and the PR head are both re-failed"
    );
    let line = group_transition_line(&rev);
    assert!(line.contains("re-failed 1 merge-group commit(s)"), "{line}");
    assert!(!line.contains("residual window"), "{line}");
}

#[test]
fn group_refail_errors_surface_in_the_audit_line() {
    for (what, groups) in [
        ("status write fails", {
            let mut g = Groups::new(Ok(group_with_pr()));
            g.status_fails = true;
            g
        }),
        ("discovery fails", Groups::new(Err("queue unreadable".into()))),
    ] {
        let (gh, ev) = (Gh::new(), MemoryEventSink::default());
        hand(&gh, &ev).unwrap();
        let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
        let rev = revoke_for_transition_groups(&c, &groups, PR, "stale-verdict").unwrap();
        assert!(rev.refailed.is_err(), "{what}");
        assert!(!rev.passed_checks_withdrawn(), "{what}");
        assert!(rev.safe_to_transition(), "{what}: grant revoke still confirmed");
        let line = group_transition_line(&rev);
        assert!(line.contains("merge-group re-fail NOT confirmed"), "{what}: {line}");
        assert!(line.contains("residual window"), "{what}: {line}");
        assert!(gh.queued.borrow().is_none(), "{what}: dequeue still attempted");
    }
}

// ------------------------------------------------- head status (#12496)

#[test]
fn handoff_posts_the_head_status_the_ruleset_requires() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    assert_eq!(gh.head_status.borrow().get(SHA1), Some(&StatusState::Success));
}

#[test]
fn handoff_aborts_and_unauthorizes_when_the_head_status_cannot_be_posted() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.status_fails.set(true);
    let r = hand(&gh, &ev);
    assert!(matches!(r, Err(HandoffFailure::Authz(HandoffError::HeadStatus(_)))), "{r:?}");
    assert_eq!(render_handoff(PR, SHA1, &r).code, 3);
    assert!(gh.queued.borrow().is_none());
    assert!(!ev_has_enqueued(&ev));
    let rec = latest_record(&gh.comments.borrow(), PR);
    assert!(matches!(rec, GrantRecord::Revoked { .. }), "grant rolled back: {rec:?}");
}

fn ev_has_enqueued(ev: &MemoryEventSink) -> bool {
    kinds(ev).contains(&EventKind::Enqueued)
}

#[test]
fn group_revoke_reports_a_failed_head_write() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    hand(&gh, &ev).unwrap();
    let mut groups = Groups::new(Ok(group_with_pr()));
    groups.status_fails = true;
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(1));
    let rev = revoke_for_transition_groups(&c, &groups, PR, "stale-verdict").unwrap();
    assert!(rev.head_failed.is_err());
    assert!(group_transition_line(&rev).contains("PR head status failure NOT confirmed"));
}

#[test]
fn the_dropped_infra_revoke_names_the_cancelled_jobs() {
    let (gh, _, _) = infra_drop(Ok(vec![run("ci", "success", 0), run("shard-3", "cancelled", 0)]));
    assert_eq!(gh.count("Cancelled or timed-out group job(s): `shard-3`."), 1);
}

#[test]
fn a_declined_infra_refinement_says_which_guard_declined() {
    let (gh, _, _) = infra_drop(Ok(vec![run("shard-3", "cancelled", 1)]));
    assert_eq!(gh.count("a step of `shard-3` ended `failure`"), 1);
    let (gh, _, _) = infra_drop(Ok(vec![run("a", "cancelled", 0), run("lint", "failure", 2)]));
    assert_eq!(gh.count("`lint` ended with a real failure"), 1);
    let (gh, _, _) = infra_drop(Err("HTTP 403".to_string()));
    assert_eq!(gh.count("check runs were unreadable"), 1);
}

#[test]
fn a_retry_spent_drop_says_so() {
    let (gh, ev, _) = infra_drop(Ok(vec![run("t", "cancelled", 0)]));
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(10));
    assert!(handoff(&c, PR, SHA1, &required_ok).is_ok());
    gh.github_drops(Some(FAILED_CHECKS), t0() + Duration::minutes(13));
    let c = ctx(&gh, &ev, MergeMode::Queue, t0() + Duration::minutes(14));
    let _ = reconcile_pr(&c, PR);
    assert_eq!(gh.count("already had its one infra retry"), 1);
}

#[cfg(unix)]
#[test]
fn fresh_host_broker_policy_refuses_before_any_handoff_write() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use super::gh_lifecycle::GhLifecycleForge;
    use super::status_route::{BROKER_REQUIRED_KEY, ROUTE_LOG_RELATIVE_PATH};
    use crate::test_git_helpers::run as git;

    const CHILD: &str = "LOOM_TEST_REQUIRED_BROKER_HANDOFF_CHILD";
    const TARGET: &str = "review/policy-required";
    // Run the normal constructor with its real defaults loader. The child
    // alone sees the synthetic policy, even when other tests run in parallel.
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let defaults = config.path().join("defaults.json");
        std::fs::write(
            &defaults,
            serde_json::json!({"forge": {"mergeQueue": {"brokerRequiredRepos": [TARGET]}}})
                .to_string(),
        )
        .unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let test = format!("{module}::fresh_host_broker_policy_refuses_before_any_handoff_write");
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("LOOM_CONFIG_DEFAULTS_FILE", &defaults)
            .env_remove("GH_HOST")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("required-broker-handoffs-checked"),
            "{stdout}\n{stderr}"
        );
        return;
    }

    let checkout = || {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("https://github.com/{TARGET}.git"),
            ],
        );
        std::fs::create_dir(dir.path().join(".loom")).unwrap();
        std::fs::write(dir.path().join(".loom/config.json"), "{}").unwrap();
        dir
    };
    let registered = checkout();
    let roots = [registered.path().to_path_buf()];
    for (registry, root_class) in [
        (Some(roots.as_slice()), "registered-other"),
        (None, "unverified"),
    ] {
        let invocation = checkout();
        let log = invocation.path().join(ROUTE_LOG_RELATIVE_PATH);
        assert!(!log.exists());
        assert!(!registered.path().join(ROUTE_LOG_RELATIVE_PATH).exists());
        let writer = invocation.path().join("writer-gh");
        std::fs::write(&writer, "#!/bin/sh\n: > \"$0.called\"\nexit 91\n").unwrap();
        std::fs::set_permissions(&writer, std::fs::Permissions::from_mode(0o700)).unwrap();
        let statuses = GhLifecycleForge::new_with_registry(
            writer.to_str().unwrap(),
            invocation.path(),
            TARGET,
            registry,
        )
        .unwrap();
        let gh = Gh::new();
        let events = MemoryEventSink::default();
        let ctx = Ctx {
            statuses: &statuses,
            ..ctx(&gh, &events, MergeMode::Queue, t0())
        };

        let error = handoff(&ctx, PR, SHA1, &required_ok).unwrap_err();
        assert_eq!(gh.comments.borrow().len(), 1, "no grant or rollback");
        assert!(!writer.with_extension("called").exists(), "no writer call");
        assert!(gh.queued.borrow().is_none(), "no queue entry");
        assert!(events.all().is_empty(), "no queue event");
        let HandoffFailure::Authz(HandoffError::BrokerUnavailable(ref detail)) = error else {
            panic!("expected a typed pre-grant broker refusal, got {error:?}");
        };
        assert!(detail.contains(BROKER_REQUIRED_KEY), "{detail}");
        assert!(!detail.contains("earlier handoff") && !detail.contains("delete"), "{detail}");
        // #16588: the refusal is typed end to end — the sentinel line, the
        // step line's `reason=`, and the refusal text's own code.
        assert_eq!(error.stop_reason(), Some("broker_unavailable"));
        assert!(error.to_string().contains("[BROKER_UNAVAILABLE]"), "{error}");
        let report = render_handoff(PR, SHA1, &Err(error));
        assert_eq!(report.code, 3);
        assert_eq!(
            report.stdout.first().map(String::as_str),
            Some("LOOM-MERGE-QUEUE-REFUSED pr=7 reason=broker_unavailable")
        );

        let text = std::fs::read_to_string(log).unwrap();
        assert!(!text.contains(invocation.path().to_str().unwrap()));
        assert!(!text.contains(registered.path().to_str().unwrap()));
        let records: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2, "one route record and one attempt");
        let attempt = &records[1];
        assert_eq!(attempt["pr"], PR);
        assert_eq!(attempt["head_sha"], SHA1);
        assert_eq!(attempt["root_class"], root_class);
        assert_eq!(attempt["route"], "refused");
        assert_eq!(attempt["refusal"], "broker-missing");
        assert_eq!(attempt["operation"], "probe_status");
        assert_eq!(attempt["outcome"], "probe_refused");
    }
    println!("required-broker-handoffs-checked");
}

/// The status write of the two-checkout fixture (#16588): through the real
/// forge (so the synthetic broker is asked), and into the fake forge's own
/// status map too, since its queue enqueues only a head whose required check
/// it can see. The gate and the handoff boundary are the real forge's.
struct BrokerAndForge<'a>(&'a super::gh_lifecycle::GhLifecycleForge, &'a Gh);

impl StatusApi for BrokerAndForge<'_> {
    fn post_status(&self, commit: &str, state: StatusState, d: &str) -> Result<(), String> {
        self.0.post_status(commit, state, d)?;
        self.1.post_status(commit, state, d)
    }
    fn post_pr_status(
        &self,
        pr: u32,
        commit: &str,
        state: StatusState,
        d: &str,
    ) -> Result<(), String> {
        self.0.post_pr_status(pr, commit, state, d)?;
        self.1.post_pr_status(pr, commit, state, d)
    }
    fn can_post_statuses(&self) -> Result<(), String> {
        self.0.can_post_statuses()
    }
    fn begin_handoff(&self, pr: u32, head: &str) {
        self.0.begin_handoff(pr, head);
    }
    fn broker_unavailable(&self, why: &str) -> bool {
        self.0.broker_unavailable(why)
    }
}

/// #16588: one registered worker, two checkout contexts, one broker-required
/// target and a synthetic status writer. The context that resolves the broker
/// — the registered workspace, where `forge.mergeQueue.statusCommand` lives —
/// completes the exact-head grant, posts the status through the writer and
/// enqueues. The isolated clone, declared broker-required by its dispatcher
/// but seeing no registry, policy or route record of its own, performs none
/// of those writes, refuses with the typed `broker_unavailable` reason, and
/// records the refusal where the next attempt can read it. Without the
/// declaration the same clone would have selected the direct writer.
#[cfg(unix)]
#[test]
fn a_broker_required_target_hands_off_only_from_a_checkout_that_resolves_the_broker() {
    use std::os::unix::fs::PermissionsExt;

    use super::gh_lifecycle::GhLifecycleForge;
    use super::status_route::{BROKER_REQUIRED_ENV, ROUTE_LOG_RELATIVE_PATH};
    use crate::test_git_helpers::run as git;

    const TARGET: &str = "review/two-checkouts";
    let checkout = |config: &str| {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("https://github.com/{TARGET}.git"),
            ],
        );
        std::fs::create_dir(dir.path().join(".loom")).unwrap();
        std::fs::write(dir.path().join(".loom/config.json"), config).unwrap();
        dir
    };
    // The synthetic status writer: records its argv, posts nothing anywhere.
    let registered = checkout("{}");
    let writer = registered.path().join("status-writer");
    std::fs::write(&writer, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.journal\"\nexit 0\n")
        .unwrap();
    std::fs::set_permissions(&writer, std::fs::Permissions::from_mode(0o700)).unwrap();
    let journal = writer.with_extension("journal");
    std::fs::write(
        registered.path().join(".loom/config.json"),
        format!(
            r#"{{"forge":{{"mergeQueue":{{"statusCommand":[{}]}}}}}}"#,
            serde_json::json!(writer.to_str().unwrap())
        ),
    )
    .unwrap();
    let isolated = checkout("{}");
    assert!(!isolated.path().join(".loom-local").exists());

    // --- the capable context: the registered workspace itself. The status
    // write goes through the synthetic broker; the fake forge's own status
    // map is told too, since its queue enqueues only a head whose required
    // check it can see.
    let roots = [registered.path().to_path_buf()];
    let capable = GhLifecycleForge::new_with_registry(
        "/nonexistent/gh",
        registered.path(),
        TARGET,
        Some(&roots),
    )
    .unwrap();
    let (gh, events) = (Gh::new(), MemoryEventSink::default());
    let tapped = BrokerAndForge(&capable, &gh);
    let handoff_ctx = Ctx {
        statuses: &tapped,
        ..ctx(&gh, &events, MergeMode::Queue, t0())
    };
    let out = handoff(&handoff_ctx, PR, SHA1, &required_ok).unwrap();
    assert!(matches!(out, EnqueueOutcome::Enqueued { .. }), "{out:?}");
    assert_eq!(
        gh.head_status.borrow().get(SHA1),
        Some(&StatusState::Success),
        "the exact head carries the authorization"
    );
    let posts = std::fs::read_to_string(&journal).unwrap();
    let writer_lines: Vec<&str> = posts.lines().collect();
    assert_eq!(writer_lines.len(), 2, "one probe, one post: {posts}");
    assert!(writer_lines[0].contains("--dry-run"), "the probe: {}", writer_lines[0]);
    assert!(
        writer_lines[1].contains(&format!("--repo {TARGET} --sha {SHA1}"))
            && writer_lines[1].contains(&format!("--context {REQUIRED_CHECK_CONTEXT}"))
            && writer_lines[1].contains("--state success")
            && writer_lines[1].contains(&format!("--pr {PR}"))
            && !writer_lines[1].contains("--dry-run"),
        "the exact-head post: {}",
        writer_lines[1]
    );
    assert!(gh.queued.borrow().is_some(), "enqueued");
    assert!(ev_has_enqueued(&events), "the enqueue is recorded");
    let text = std::fs::read_to_string(registered.path().join(ROUTE_LOG_RELATIVE_PATH)).unwrap();
    assert!(text.contains("\"route\":\"command\""), "{text}");
    assert!(text.contains("\"outcome\":\"post_ok\""), "{text}");

    // --- the incapable context: the isolated clone, declared broker-required.
    let statuses = GhLifecycleForge::new_declaring(
        "/nonexistent/gh",
        isolated.path(),
        TARGET,
        Some(&[]),
        Some(TARGET),
    )
    .unwrap();
    let (gh, events) = (Gh::new(), MemoryEventSink::default());
    let handoff_ctx = Ctx {
        statuses: &statuses,
        ..ctx(&gh, &events, MergeMode::Queue, t0())
    };
    let error = handoff(&handoff_ctx, PR, SHA1, &required_ok).unwrap_err();
    assert_eq!(gh.comments.borrow().len(), 1, "no grant or rollback");
    assert!(gh.queued.borrow().is_none(), "no queue entry");
    assert!(events.all().is_empty(), "no queue event");
    let HandoffFailure::Authz(HandoffError::BrokerUnavailable(detail)) = &error else {
        panic!("expected a typed broker refusal, got {error:?}");
    };
    assert!(detail.contains(BROKER_REQUIRED_ENV), "{detail}");
    assert_eq!(error.stop_reason(), Some("broker_unavailable"));
    let report = render_handoff(PR, SHA1, &Err(error));
    assert_eq!(report.code, 3);
    assert_eq!(
        report.stdout.first().map(String::as_str),
        Some("LOOM-MERGE-QUEUE-REFUSED pr=7 reason=broker_unavailable")
    );
    assert_eq!(
        std::fs::read_to_string(&journal).unwrap().lines().count(),
        2,
        "the writer was not asked to probe or post"
    );
    let text = std::fs::read_to_string(isolated.path().join(ROUTE_LOG_RELATIVE_PATH)).unwrap();
    assert!(text.contains("\"root_class\":\"invocation-checkout\""), "{text}");
    assert!(text.contains("\"refusal\":\"broker-missing\""), "{text}");
    assert!(text.contains("\"outcome\":\"probe_refused\""), "{text}");

    // --- the control: the same clone without the declaration keeps today's
    // direct route (a repository that never configured a broker).
    GhLifecycleForge::new_declaring("/nonexistent/gh", isolated.path(), TARGET, Some(&[]), None)
        .unwrap();
    let text = std::fs::read_to_string(isolated.path().join(ROUTE_LOG_RELATIVE_PATH)).unwrap();
    assert!(text.contains("\"route\":\"direct\""), "unchanged: {text}");
}

#[test]
fn a_missing_merge_decision_record_reaches_the_caller() {
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    gh.decision_comment_fails.set(true);
    let c = ctx(&gh, &ev, MergeMode::Queue, t0());
    let mut unrecorded = None;
    assert!(handoff_noting(&c, PR, SHA1, &required_ok, &mut unrecorded).is_ok());
    assert!(unrecorded.unwrap().contains("NOT recorded"));
}

/// The audit comment `merge-pr.sh --release-hold` writes for `head` (#18107).
fn release_audit(head: &str, base: &str) -> String {
    use crate::merge_pr::hold_release::{evaluate, Decision, Freshness, Lineage};
    let comments = format!(
        "<!-- champion:hold-state head={head} -->\n<!-- loom:verdict-sha sha={head} verdict=approved -->"
    );
    match evaluate(
        "7",
        base,
        "loom:pr\nloom:blocked",
        &comments,
        head,
        "operator",
        Ok(&Freshness::default()),
        false,
        &|_| Lineage::Other,
    ) {
        Decision::Release(body) => body,
        Decision::Refuse(why) => panic!("{why}"),
    }
}

#[test]
fn a_recorded_operator_release_is_authorized_and_enqueued_by_the_handoff() {
    use crate::merge_pr::kept_set::tests::released_widening_gate as gate;
    let (gh, ev) = (Gh::new(), MemoryEventSink::default());
    *gh.kept_gate.borrow_mut() =
        Some(Box::new(gate(SHA1, "operator", "User", release_audit(SHA1, "main"))));
    assert!(matches!(hand(&gh, &ev), Ok(EnqueueOutcome::Enqueued { .. })));
    assert_eq!(gh.queued.borrow().as_deref(), Some(SHA1));
    assert_eq!(gh.head_status.borrow().get(SHA1), Some(&StatusState::Success));
    assert_eq!(gh.find("kept-set=operator-release").len(), 1);
}

#[test]
fn a_forged_inapplicable_or_outrun_release_is_never_authorized() {
    use crate::merge_pr::kept_set::tests::released_widening_gate as gate;
    for (why, head, login, kind, named, base) in [
        ("a bot's comment", SHA1, "operator", "Bot", SHA1, "main"),
        ("not an operator", SHA1, "outsider", "User", SHA1, "main"),
        ("another head", SHA1, "operator", "User", SHA2, "main"),
        ("a head moved by an unreviewed diff", SHA2, "operator", "User", SHA1, "main"),
        ("retargeted after release", SHA1, "operator", "User", SHA1, "release/v1"),
    ] {
        let (gh, ev) = (Gh::new(), MemoryEventSink::default());
        *gh.head.borrow_mut() = head.into();
        *gh.comments.borrow_mut() = vec![verdict(head)];
        *gh.kept_gate.borrow_mut() =
            Some(Box::new(gate(head, login, kind, release_audit(named, base))));
        let got = handoff(&ctx(&gh, &ev, MergeMode::Queue, t0()), PR, head, &required_ok);
        assert!(matches!(got, Err(HandoffFailure::KeptSet(_))), "{why}: {got:?}");
        assert!(gh.queued.borrow().is_none(), "{why}");
        assert!(gh.head_status.borrow().is_empty(), "{why}");
    }
}
