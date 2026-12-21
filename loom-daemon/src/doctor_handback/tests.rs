use super::*;
use serde_json::json;

const PUSHED: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
const OTHER: &str = "ed058db8c0000000000000000000000000000000";

fn snap(labels: &[&str], head: &str) -> Snapshot {
    Snapshot {
        labels: labels.iter().map(|s| (*s).to_string()).collect(),
        head_sha: head.to_string(),
    }
}

/// An in-memory PR. `after_add` labels land (a rival's write) right after the
/// hand-back's add; `reads_fail_from` makes the Nth and later reads fail.
#[derive(Default)]
struct Fake {
    labels: Vec<String>,
    head: String,
    fail_add: bool,
    /// Only adds of this label fail.
    fail_add_of: Option<&'static str>,
    fail_remove: Vec<&'static str>,
    after_add: Vec<&'static str>,
    after_add_remove: Vec<&'static str>,
    /// `(removed, lands)`: a rival's label lands right after `removed` is deleted.
    after_remove: Vec<(&'static str, &'static str)>,
    /// What `rejected_at` answers: a trusted changes-requested marker at the head.
    rejected: Option<bool>,
    /// Answers for successive `rejected_at` calls, before falling back to `rejected`.
    rejected_seq: Vec<Option<bool>>,
    /// What `rejected_precedes_claim` answers: the newest marker at the head
    /// predates the claim and was never edited. `Some(false)` is the
    /// conservative default, matching today's behaviour.
    precedes_claim: Option<bool>,
    /// Answers for successive `rejected_precedes_claim` calls, before falling
    /// back to `precedes_claim`.
    precedes_seq: Vec<Option<bool>>,
    /// Comment records plus the claim time. When set, both rejection
    /// questions are answered from these records by the production
    /// predicates, the way `GhHandback` answers them, instead of from the
    /// scripted fields above. Label writes never touch them.
    comments: Option<(Vec<serde_json::Value>, DateTime<Utc>)>,
    /// A rival's comment that lands right after `loom:changes-requested` is
    /// removed (record-backed mode only).
    comment_after_changes_removal: Option<serde_json::Value>,
    /// The last `rejected_at` answer was "a marker is there".
    marker_seen: bool,
    /// The head becomes this right after the hand-back's add.
    head_after_add: Option<&'static str>,
    /// The head each successive read returns, before falling back to `head`.
    head_by_read: Vec<&'static str>,
    /// The heads [`Forge::pushed_head`] reported, in order.
    confirmed: Vec<String>,
    /// `(read, label)`: that read (1-based) still lists `label` although its
    /// removal has landed — the forge's read lagging its own DELETE (#17555).
    lagging_reads: Vec<(usize, &'static str)>,
    grant_receipt: Option<Result<(), String>>,
    reads: usize,
    reads_fail_from: Option<usize>,
    calls: Vec<String>,
}

impl Fake {
    fn new(labels: &[&str], head: &str) -> Self {
        Self {
            labels: labels.iter().map(|s| (*s).to_string()).collect(),
            head: head.to_string(),
            rejected: Some(false),
            precedes_claim: Some(false),
            ..Self::default()
        }
    }
    fn sorted(&self) -> Vec<String> {
        let mut l = self.labels.clone();
        l.sort();
        l
    }
    fn writes(&self) -> Vec<&str> {
        self.calls
            .iter()
            .filter(|c| {
                c.as_str() != "read"
                    && c.as_str() != "rejected_at"
                    && c.as_str() != "rejected_precedes_claim"
            })
            .map(String::as_str)
            .collect()
    }
}

impl Forge for Fake {
    fn read(&mut self) -> Option<Snapshot> {
        self.calls.push("read".into());
        self.reads += 1;
        if self.reads_fail_from.is_some_and(|n| self.reads >= n) {
            return None;
        }
        let head_sha = if self.head_by_read.is_empty() {
            self.head.clone()
        } else {
            self.head_by_read.remove(0).to_string()
        };
        let mut labels = self.labels.clone();
        for (_, label) in self.lagging_reads.iter().filter(|(n, _)| *n == self.reads) {
            if !labels.iter().any(|l| l == label) {
                labels.push((*label).to_string());
            }
        }
        Some(Snapshot { labels, head_sha })
    }
    fn record_grant_head(&mut self, head: &str) -> Result<(), String> {
        if let Some(result) = &self.grant_receipt {
            self.calls.push(format!("record grant head {head}"));
            return result.clone();
        }
        Ok(())
    }
    fn pushed_head(&mut self, head: &str) {
        self.confirmed.push(head.to_string());
    }
    fn add(&mut self, label: &str) -> bool {
        self.calls.push(format!("add {label}"));
        if self.fail_add || self.fail_add_of == Some(label) {
            return false;
        }
        if !self.labels.iter().any(|l| l == label) {
            self.labels.push(label.to_string());
        }
        for l in std::mem::take(&mut self.after_add) {
            if !self.labels.iter().any(|x| x == l) {
                self.labels.push(l.to_string());
            }
        }
        if let Some(h) = self.head_after_add.take() {
            self.head = h.to_string();
        }
        for l in std::mem::take(&mut self.after_add_remove) {
            self.labels.retain(|x| x != l);
        }
        true
    }
    fn remove(&mut self, label: &str) -> bool {
        self.calls.push(format!("remove {label}"));
        if self.fail_remove.contains(&label) {
            return false;
        }
        self.labels.retain(|l| l != label);
        // A label DELETE deletes no comment: the records only ever grow.
        if label == CHANGES {
            if let (Some((records, _)), Some(c)) =
                (self.comments.as_mut(), self.comment_after_changes_removal.take())
            {
                records.push(c);
            }
        }
        for (_, lands) in self.after_remove.iter().filter(|(r, _)| *r == label) {
            if !self.labels.iter().any(|x| x == lands) {
                self.labels.push((*lands).to_string());
            }
        }
        true
    }
    fn rejected_at(&mut self, head: &str) -> Option<bool> {
        self.calls.push("rejected_at".into());
        let answer = if let Some((records, _)) = &self.comments {
            let n =
                crate::verdict_gate::count_markers(records, head, VerdictKind::ChangesRequested);
            Some(n > 0)
        } else if self.rejected_seq.is_empty() {
            self.rejected
        } else {
            self.rejected_seq.remove(0)
        };
        // The forge cannot do this: a marker lives in a comment, and nothing
        // the hand-back writes (label adds and removes) deletes a comment. A
        // script that needs it is modelling a forge that does not exist
        // (#13936: the same-sha test passed on exactly such a script).
        assert!(
            !(self.marker_seen && answer == Some(false)),
            "fake scripted a marker that vanished between two reads"
        );
        self.marker_seen = answer == Some(true);
        answer
    }
    fn rejected_precedes_claim(&mut self, head: &str) -> Option<bool> {
        self.calls.push("rejected_precedes_claim".into());
        if let Some((records, claimed_at)) = &self.comments {
            return rejection_precedes_claim(records, head, *claimed_at);
        }
        if !self.precedes_seq.is_empty() {
            return self.precedes_seq.remove(0);
        }
        self.precedes_claim
    }
}

fn names(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|s| (*s).to_string()).collect();
    v.sort();
    v
}

// --- decide: one test per outcome row ---------------------------------------

#[test]
fn claim_intact_same_head_nothing_advanced_hands_back() {
    let s = snap(&[CHANGES, CLAIM], PUSHED);
    assert_eq!(decide(Some(&s), PUSHED), Plan::HandBack);
    // A Doctor treating a CI failure with no changes-requested label.
    let s = snap(&[CLAIM, "loom:ci-failure"], PUSHED);
    assert_eq!(decide(Some(&s), &PUSHED.to_uppercase()), Plan::HandBack);
}

#[test]
fn claim_intact_but_advanced_releases_only_the_claim() {
    for on in ADVANCED {
        let s = snap(&[CLAIM, on], PUSHED);
        assert_eq!(
            decide(Some(&s), PUSHED),
            Plan::AlreadyAdvanced(vec![(*on).to_string()]),
            "{on}"
        );
    }
}

#[test]
fn claim_absent_writes_nothing() {
    let s = snap(&[CHANGES], PUSHED);
    assert_eq!(decide(Some(&s), PUSHED), Plan::ClaimLost);
    // Claim gone wins over a moved head: there is nothing of ours to release.
    let s = snap(&[QUEUE], OTHER);
    assert_eq!(decide(Some(&s), PUSHED), Plan::ClaimLost);
}

#[test]
fn head_moved_writes_no_state_label() {
    let s = snap(&[CHANGES, CLAIM], OTHER);
    assert_eq!(decide(Some(&s), PUSHED), Plan::HeadMoved(OTHER.into()));
    // An empty expected head never matches.
    let s = snap(&[CHANGES, CLAIM], PUSHED);
    assert_eq!(decide(Some(&s), "  "), Plan::HeadMoved(PUSHED.into()));
}

#[test]
fn unreadable_fails_closed() {
    assert_eq!(decide(None, PUSHED), Plan::Unreadable);
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.reads_fail_from = Some(1);
    let out = run(&mut f, PUSHED);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    assert!(f.writes().is_empty(), "wrote {:?}", f.writes());
    assert_eq!(out.render().1, EXIT_FAILED);
}

#[test]
fn snapshot_reads_labels_and_head_from_a_pull_document() {
    let doc = json!({"head": {"sha": PUSHED}, "labels": [{"name": CLAIM}, {"name": CHANGES}]});
    assert_eq!(snapshot_from_pull(&doc), Some(snap(&[CLAIM, CHANGES], PUSHED)));
    assert_eq!(snapshot_from_pull(&json!({"labels": []})), None, "no head");
    assert_eq!(snapshot_from_pull(&json!({"head": {"sha": PUSHED}})), None, "no labels");
    assert_eq!(snapshot_from_pull(&json!({"head": {"sha": ""}, "labels": []})), None);
}

// --- run: the writes --------------------------------------------------------

#[test]
fn hand_back_adds_before_it_removes() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    assert_eq!(run(&mut f, PUSHED), Outcome::HandedBack);
    assert_eq!(
        f.writes(),
        vec![
            format!("add {QUEUE}"),
            format!("remove {CHANGES}"),
            format!("remove {CLAIM}")
        ]
    );
    assert_eq!(f.sorted(), names(&[QUEUE]));
    assert_eq!(
        run(&mut Fake::new(&[CHANGES, CLAIM], PUSHED), PUSHED)
            .render()
            .1,
        0
    );
}

#[test]
fn a_failed_add_removes_nothing() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.fail_add = true;
    let out = run(&mut f, PUSHED);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    assert_eq!(f.writes(), vec![format!("add {QUEUE}")]);
    assert_eq!(f.sorted(), names(&[CHANGES, CLAIM]), "state left in place");
}

#[test]
fn every_intermediate_state_keeps_a_lifecycle_label() {
    // Replay the hand-back's own calls one at a time and check each prefix.
    let lifecycle = [QUEUE, CHANGES, CLAIM, "loom:reviewing", "loom:pr"];
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    run(&mut f, PUSHED);
    let mut state: Vec<String> = vec![CHANGES.into(), CLAIM.into()];
    for call in f.writes() {
        if let Some(l) = call.strip_prefix("add ") {
            state.push(l.into());
        } else if let Some(l) = call.strip_prefix("remove ") {
            state.retain(|x| x != l);
        }
        assert!(
            state.iter().any(|l| lifecycle.contains(&l.as_str())),
            "after `{call}` the PR had no lifecycle label: {state:?}"
        );
    }
}

#[test]
fn already_advanced_is_a_success_that_only_releases_the_claim() {
    let mut f = Fake::new(&[CLAIM, QUEUE], PUSHED);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::AlreadyAdvanced(vec![QUEUE.into()]));
    assert_eq!(f.writes(), vec![format!("remove {CLAIM}")]);
    assert_eq!(f.sorted(), names(&[QUEUE]));
    assert_eq!(out.render().1, EXIT_ALREADY_ADVANCED);
    assert!(out
        .render()
        .0
        .starts_with("LOOM-DOCTOR-HANDBACK ALREADY-ADVANCED"));
}

#[test]
fn claim_lost_writes_nothing_at_all() {
    let mut f = Fake::new(&[CHANGES], PUSHED);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::ClaimLost);
    assert!(f.writes().is_empty());
    assert_eq!(out.render().1, EXIT_CLAIM_LOST);
}

#[test]
fn head_moved_releases_only_the_claim() {
    let mut f = Fake::new(&[CHANGES, CLAIM], OTHER);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(f.writes(), vec![format!("remove {CLAIM}")]);
    assert_eq!(f.sorted(), names(&[CHANGES]));
    assert_eq!(out.render().1, EXIT_HEAD_MOVED);
}

#[test]
fn a_claim_release_that_does_not_hold_fails() {
    let mut f = Fake::new(&[CLAIM, "loom:pr"], PUSHED);
    f.fail_remove = vec![CLAIM];
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
}

/// The #9388 incident: the Doctor pushes, the stale-verdict guard re-queues
/// the new head, a Judge approves it, and only then does the Doctor's
/// hand-back run. The result must be `loom:pr` alone.
#[test]
fn incident_sequence_guard_requeues_judge_approves_then_doctor_hands_back() {
    // Doctor claimed a changes-requested PR and pushed PUSHED.
    let mut pr = vec![CHANGES.to_string(), CLAIM.to_string()];
    // Stale-verdict guard: head moved, so changes-requested -> review-requested.
    pr.retain(|l| l != CHANGES);
    pr.push(QUEUE.into());
    // Judge: verdict-labels approved (add loom:pr, drop the queue labels).
    pr.push("loom:pr".into());
    pr.retain(|l| l != QUEUE && l != "loom:reviewing");
    let refs: Vec<&str> = pr.iter().map(String::as_str).collect();
    let mut f = Fake::new(&refs, PUSHED);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::AlreadyAdvanced(vec!["loom:pr".into()]));
    assert_eq!(f.sorted(), names(&["loom:pr"]), "no review-requested re-added");
    assert!(!f.writes().iter().any(|w| w.starts_with("add ")));
}

/// Same incident, but the Judge's approval lands between the hand-back's
/// pre-read and its re-read: the hand-back withdraws its own add.
#[test]
fn a_verdict_landing_during_the_write_withdraws_the_own_add() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_add = vec!["loom:pr"];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec!["loom:pr".into()]));
    assert_eq!(f.sorted(), names(&["loom:pr"]));
    assert_eq!(f.writes().last().copied(), Some(format!("remove {QUEUE}").as_str()));
    assert_eq!(out.render().1, EXIT_RACED);
}

#[test]
fn a_rival_that_already_displaced_the_add_is_reported_not_failed() {
    // A changes-requested verdict on the new head removes review-requested itself.
    let mut f = Fake::new(&[CLAIM, "loom:ci-failure"], PUSHED);
    f.after_add = vec![CHANGES];
    f.after_add_remove = vec![QUEUE];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert!(f.labels.iter().any(|l| l == CHANGES));
}

// --- the CI-failure companion (#15020) ---------------------------------------

/// The stall shape this closes: a Doctor treats a CI-failing verdict
/// (`changes-requested` + `ci-failure`), and the hand-back must not leave the
/// companion behind — `verdict_gate` refuses to approve that pair and
/// `ci_gate_recovery` skips it.
#[test]
fn a_hand_back_clears_the_ci_failure_companion_with_changes() {
    let mut f = Fake::new(&[CHANGES, CLAIM, CI_FAILURE], PUSHED);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HandedBack);
    assert_eq!(f.sorted(), names(&[QUEUE]));
    assert!(f
        .writes()
        .contains(&format!("remove {CI_FAILURE}").as_str()));
    assert_eq!(out.render().1, 0);
    assert!(out.render().0.contains(CI_FAILURE));
    // A concurrent pass already took it off: removing an absent label is a
    // no-op, not an error.
    let mut f = Fake::new(&[CHANGES, CLAIM, CI_FAILURE], PUSHED);
    f.after_add_remove = vec![CI_FAILURE];
    assert_eq!(run(&mut f, PUSHED), Outcome::HandedBack);
    assert_eq!(f.sorted(), names(&[QUEUE]));
}

/// The companion without its rejection (a Doctor treating a CI failure whose
/// `changes-requested` is already gone) is cleared the same way.
#[test]
fn a_hand_back_clears_a_lone_ci_failure_label() {
    let mut f = Fake::new(&[CLAIM, CI_FAILURE], PUSHED);
    assert_eq!(run(&mut f, PUSHED), Outcome::HandedBack);
    assert_eq!(f.sorted(), names(&[QUEUE]));
}

#[test]
fn a_hand_back_without_ci_failure_writes_no_ci_failure_call() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    assert_eq!(run(&mut f, PUSHED), Outcome::HandedBack);
    assert!(!f.writes().iter().any(|w| w.contains(CI_FAILURE)), "{:?}", f.writes());
}

/// The claim-only outcomes never touch the companion: only the full hand-back
/// write path clears it.
#[test]
fn already_advanced_claim_lost_and_head_moved_never_touch_ci_failure() {
    let mut f = Fake::new(&[CLAIM, QUEUE, CI_FAILURE], PUSHED);
    assert_eq!(run(&mut f, PUSHED), Outcome::AlreadyAdvanced(vec![QUEUE.into()]));
    assert!(!f.writes().iter().any(|w| w.contains(CI_FAILURE)));
    let mut f = Fake::new(&[CHANGES, CI_FAILURE], PUSHED);
    assert_eq!(run(&mut f, PUSHED), Outcome::ClaimLost);
    assert!(!f.writes().iter().any(|w| w.contains(CI_FAILURE)));
    let mut f = Fake::new(&[CHANGES, CLAIM, CI_FAILURE], OTHER);
    assert_eq!(run(&mut f, PUSHED), Outcome::HeadMoved(OTHER.into()));
    assert!(!f.writes().iter().any(|w| w.contains(CI_FAILURE)));
}

/// A fresh rejection is kept, and so is its possible CI companion: the label
/// may be the new verdict's own.
#[test]
fn a_fresh_rejection_keeps_the_ci_failure_companion() {
    let mut f = Fake::new(&[CHANGES, CLAIM, CI_FAILURE], PUSHED);
    f.rejected = Some(true);
    f.precedes_claim = Some(false);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES, CI_FAILURE]));
    assert!(!f
        .writes()
        .contains(&format!("remove {CI_FAILURE}").as_str()));
}

/// A head move during the write stands down and restores what it touched,
/// the CI companion with the rejection it belongs to.
#[test]
fn a_head_move_during_the_write_restores_the_ci_failure_companion() {
    let mut f = Fake::new(&[CHANGES, CLAIM, CI_FAILURE], PUSHED);
    f.head_after_add = Some(OTHER);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(f.sorted(), names(&[CHANGES, CI_FAILURE]), "pre-state restored minus the claim");
}

#[test]
fn a_ci_failure_removal_that_does_not_hold_fails() {
    let mut f = Fake::new(&[CLAIM, CI_FAILURE], PUSHED);
    f.fail_remove = vec![CI_FAILURE];
    let out = run(&mut f, PUSHED);
    assert!(
        matches!(&out, Outcome::Failed(why) if why.contains("still carries loom:ci-failure")),
        "{out:?}"
    );
}

#[test]
fn a_withdrawal_that_fails_is_loud() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_add = vec!["loom:pr"];
    f.fail_remove = vec![QUEUE];
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
}

/// A Judge claim is an overlay on `loom:review-requested`, not a verdict: one
/// landing mid-write must leave both labels on, never withdraw the queue label.
#[test]
fn a_judge_claim_landing_during_the_write_keeps_the_queue_label() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_add = vec!["loom:reviewing"];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HandedBack);
    assert_eq!(f.sorted(), names(&[QUEUE, "loom:reviewing"]));
    assert!(!f.writes().contains(&format!("remove {QUEUE}").as_str()));
}

#[test]
fn an_unverifiable_or_partial_hand_back_fails() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.reads_fail_from = Some(2);
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.fail_remove = vec![CHANGES];
    let out = run(&mut f, PUSHED);
    assert!(
        matches!(&out, Outcome::Failed(why) if why.contains("still carries loom:changes-requested")),
        "{out:?}"
    );
}

/// A raced hand-back whose claim release failed is not "done": exit 13 tells
/// the Doctor to write nothing more, which would strand `loom:treating`.
#[test]
fn a_race_that_leaves_the_claim_on_is_a_failure_not_a_race() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_add = vec!["loom:pr"];
    f.fail_remove = vec![CLAIM];
    let out = run(&mut f, PUSHED);
    assert!(
        matches!(&out, Outcome::Failed(why) if why.contains("still carries loom:treating")),
        "{out:?}"
    );
    // The own add is still withdrawn, so the verdict label stands alone.
    assert!(!f.labels.iter().any(|l| l == QUEUE), "{:?}", f.labels);
    assert_eq!(out.render().1, EXIT_FAILED);
}

/// The normal feedback path starts with CHANGES + CLAIM. A Judge that rejected
/// the pushed head meanwhile left CHANGES on: it is the new rejection, so the
/// hand-back must keep it and report a race, not delete it and report failure.
#[test]
fn a_new_rejection_during_a_hand_back_that_starts_with_changes_is_kept() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]), "rejection kept, claim and own add gone");
    assert!(!f.writes().contains(&format!("remove {CHANGES}").as_str()));
    assert_eq!(out.render().1, EXIT_RACED);
}

/// The Judge's rejection lands just after the hand-back deleted the old
/// CHANGES: the survivor is a raced verdict, not a failed transition.
#[test]
fn a_rejection_landing_right_after_the_changes_removal_is_a_race() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_remove = vec![(CHANGES, CHANGES)];
    f.after_add_remove = vec![];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]));
}

/// Verdict evidence that cannot be read must not be guessed: nothing but the
/// own add is touched, and that is withdrawn.
#[test]
fn unreadable_verdict_evidence_leaves_changes_and_claim_alone() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = None;
    let out = run(&mut f, PUSHED);
    assert!(matches!(&out, Outcome::Failed(why) if why.contains("withdrew own")), "{out:?}");
    assert_eq!(f.sorted(), names(&[CHANGES, CLAIM]));
}

/// `rejected_at` said no, then a Judge on another host rejected the pushed head
/// before the DELETE: the DELETE took the new rejection, so it is put back.
#[test]
fn a_rejection_landing_between_the_evidence_read_and_the_delete_is_restored() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected_seq = vec![Some(false), Some(true)];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]), "rejection restored, claim and own add gone");
    assert_eq!(out.render().1, EXIT_RACED);
}

#[test]
fn a_rejection_that_cannot_be_restored_is_loud() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected_seq = vec![Some(false), Some(true)];
    f.fail_add_of = Some(CHANGES);
    let out = run(&mut f, PUSHED);
    assert!(
        matches!(&out, Outcome::Failed(why) if why.contains("could not be restored")),
        "{out:?}"
    );
}

#[test]
fn unreadable_evidence_after_the_delete_restores_changes_and_withdraws_the_add() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected_seq = vec![Some(false), None];
    let out = run(&mut f, PUSHED);
    assert!(matches!(&out, Outcome::Failed(why) if why.contains("restored it")), "{out:?}");
    assert_eq!(
        f.sorted(),
        names(&[CHANGES, CLAIM]),
        "pre-state restored, claim kept for a retry"
    );
}

/// A push between the first read and the verifying read: the hand-back is not
/// verified for that head, so it stands down and restores what it touched.
#[test]
fn a_head_that_moves_during_the_write_is_not_a_verified_hand_back() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(out.render().1, EXIT_HEAD_MOVED);
    assert_eq!(f.sorted(), names(&[CHANGES]), "pre-state restored minus the claim");
}

#[test]
fn a_head_move_with_no_changes_label_keeps_the_queue_label() {
    // `loom:ci-failure` is informational, not a lifecycle label: with the claim
    // gone, the queue label is the only thing keeping the PR in a queue.
    let mut f = Fake::new(&[CLAIM, "loom:ci-failure"], PUSHED);
    f.head_after_add = Some(OTHER);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(f.sorted(), names(&[QUEUE, "loom:ci-failure"]));
}

/// A claim-only hand-back (no rejection label) whose head moves: nothing
/// replaces the queue label, so it must survive the stand-down.
#[test]
fn a_claim_only_head_move_keeps_the_queue_label() {
    let mut f = Fake::new(&[CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(f.sorted(), names(&[QUEUE]));
}

#[test]
fn a_claim_only_head_move_with_a_stuck_claim_keeps_the_queue_label() {
    let mut f = Fake::new(&[CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.fail_remove = vec![CLAIM];
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
    assert!(f.sorted().contains(&QUEUE.to_string()), "{:?}", f.sorted());
}

/// The queue label is withdrawn once a newer verdict already holds the PR, even
/// on a claim-only hand-back.
#[test]
fn a_claim_only_head_move_with_a_newer_approval_withdraws_the_queue_label() {
    let mut f = Fake::new(&[CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.after_add = vec!["loom:pr"];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(f.sorted(), names(&["loom:pr"]));
}

/// The old rejection was removed, then a newer head was pushed and approved:
/// the stand-down must not put the old rejection back beside `loom:pr`.
#[test]
fn a_head_move_with_a_newer_approval_does_not_restore_the_old_rejection() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.after_remove = vec![(CHANGES, "loom:pr")];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(f.sorted(), names(&["loom:pr"]), "the newer approval stands alone");
}

#[test]
fn a_head_move_with_a_stuck_claim_is_a_failure_not_a_stand_down() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.fail_remove = vec![CLAIM];
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
}

/// A head move plus a Judge claim with no verdict: the claim is an overlay on
/// the queue label, so withdrawing the queue would strand the PR if that
/// review stands down.
#[test]
fn a_head_move_with_a_newer_review_claim_keeps_the_queue_label() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.after_add = vec!["loom:reviewing"];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HeadMoved(OTHER.into()));
    assert_eq!(f.sorted(), names(&[QUEUE, "loom:reviewing"]));
}

#[test]
fn a_head_move_with_a_review_claim_and_a_stuck_doctor_claim_keeps_the_queue_label() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.after_add = vec!["loom:reviewing"];
    f.fail_remove = vec![CLAIM];
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
    assert!(f.sorted().contains(&QUEUE.to_string()), "{:?}", f.sorted());
    assert!(f.sorted().contains(&"loom:reviewing".to_string()));
}

/// The old rejection could not be put back after a head move: the queue label
/// is then the only lifecycle label left, so it must stay.
#[test]
fn a_head_move_whose_restore_fails_keeps_the_queue_label() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.fail_add_of = Some(CHANGES);
    let out = run(&mut f, PUSHED);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    assert_eq!(f.sorted(), names(&[QUEUE]));
}

#[test]
fn a_head_move_with_a_stuck_claim_and_a_failed_restore_keeps_the_queue_label() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    f.fail_add_of = Some(CHANGES);
    f.fail_remove = vec![CLAIM];
    let out = run(&mut f, PUSHED);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    assert!(f.sorted().contains(&QUEUE.to_string()), "{:?}", f.sorted());
}

/// Unreadable evidence after the DELETE and the restore fails: the own add
/// stays, so the PR keeps a lifecycle label.
#[test]
fn an_unverified_removal_whose_restore_fails_keeps_the_queue_label() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected_seq = vec![Some(false), None];
    f.fail_add_of = Some(CHANGES);
    let out = run(&mut f, PUSHED);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    assert!(f.sorted().contains(&QUEUE.to_string()), "{:?}", f.sorted());
}

// --- same-sha hand-back: the verdict being answered sits at the head (#13936)
// ----------------------------------------------------------------------------

/// The evidence reads a hand-back made, in order.
fn evidence(f: &Fake) -> Vec<&str> {
    f.calls
        .iter()
        .map(String::as_str)
        .filter(|c| c.starts_with("rejected_"))
        .collect()
}

/// The #13936 shape: the Judge's rejection sits at the head the Doctor never
/// moved (the fix needed no commit) and predates the claim — it is the
/// verdict being answered, so the hand-back completes with no new commit.
/// The marker is there on every read: removing the label does not remove the
/// Judge's comment.
#[test]
fn a_same_sha_verdict_that_predates_the_claim_is_handed_back() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    f.precedes_claim = Some(true);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HandedBack);
    assert_eq!(f.sorted(), names(&[QUEUE]));
    assert!(f.writes().contains(&format!("remove {CHANGES}").as_str()));
    assert!(!f.writes().contains(&format!("add {CHANGES}").as_str()), "{:?}", f.writes());
    assert_eq!(out.render().1, 0);
    // The check after the removal repeats the claim-time question; asking
    // "is there a marker?" again would only re-find the answered verdict.
    assert_eq!(
        evidence(&f),
        vec![
            "rejected_at",
            "rejected_precedes_claim",
            "rejected_precedes_claim"
        ]
    );
}

/// A marker at the unchanged head created during the claim is a fresh
/// rejection: the race protection keeps its teeth (also covers "two markers
/// at H, old plus fresh", where the newest one decides).
#[test]
fn a_same_sha_verdict_created_during_the_claim_still_races() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    f.precedes_claim = Some(false);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]));
    assert!(!f.writes().contains(&format!("remove {CHANGES}").as_str()));
    assert_eq!(out.render().1, EXIT_RACED);
}

/// A marker edited in place during the claim fails the unedited check and
/// races, even though its `created_at` predates the claim.
#[test]
fn a_same_sha_verdict_edited_during_the_claim_still_races() {
    let claim = chrono::DateTime::parse_from_rfc3339("2026-11-16T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let records = [json!({
        "body": format!("review\n\n<!-- loom:verdict-sha sha={PUSHED} verdict=changes-requested -->"),
        "created_at": "2026-11-16T10:00:00Z",
        "updated_at": "2026-11-16T13:00:00Z",
    })];
    assert_eq!(rejection_precedes_claim(&records, PUSHED, claim), Some(false));
}

/// An unreadable claim-time or comment read fails closed: the marker is kept
/// and the hand-back races rather than handing back a rejection it cannot
/// vouch for.
#[test]
fn an_unreadable_claim_time_keeps_the_rejection() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    f.precedes_claim = None;
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]));
    assert_eq!(out.render().1, EXIT_RACED);
}

/// Even a same-sha hand-back re-checks after the DELETE: a rejection that
/// lands in the gap is newer than the claim, so the newest marker at the head
/// no longer predates it. It is restored and reported as a race.
#[test]
fn a_new_rejection_landing_during_a_same_sha_hand_back_is_restored_and_races() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    f.precedes_seq = vec![Some(true), Some(false)];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]), "rejection restored");
    assert_eq!(out.render().1, EXIT_RACED);
}

#[test]
fn a_same_sha_rejection_that_cannot_be_restored_is_loud() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    f.precedes_seq = vec![Some(true), Some(false)];
    f.fail_add_of = Some(CHANGES);
    let out = run(&mut f, PUSHED);
    assert!(
        matches!(&out, Outcome::Failed(why) if why.contains("could not be restored")),
        "{out:?}"
    );
}

/// Unreadable evidence after the DELETE on a same-sha hand-back: the removal
/// is undone like any other unverified removal.
#[test]
fn unreadable_recheck_after_a_same_sha_removal_restores_changes() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    f.precedes_seq = vec![Some(true), None];
    let out = run(&mut f, PUSHED);
    assert!(matches!(&out, Outcome::Failed(why) if why.contains("restored it")), "{out:?}");
    assert_eq!(f.sorted(), names(&[CHANGES, CLAIM]));
}

// --- the same paths over comment records, answered by the production
// predicates (`count_markers`, `rejection_precedes_claim`) as `GhHandback`
// answers them. Label writes never change the records. ----------------------

const CLAIMED_AT: &str = "2026-11-16T12:00:00Z";

fn at(stamp: &str) -> DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339(stamp)
        .unwrap()
        .with_timezone(&Utc)
}

fn rejection(created: &str, updated: &str, sha: &str) -> serde_json::Value {
    json!({
        "body": format!("review\n\n<!-- loom:verdict-sha sha={sha} verdict=changes-requested -->"),
        "created_at": created,
        "updated_at": updated,
    })
}

/// A PR whose rejection comments are `records` and whose claim landed at
/// [`CLAIMED_AT`].
fn with_comments(records: Vec<serde_json::Value>) -> Fake {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.comments = Some((records, at(CLAIMED_AT)));
    f
}

/// #13936 end to end over records: one rejection at the unmoved head, written
/// before the claim, still there after the label is gone. Exit 0.
#[test]
fn records_a_same_sha_rejection_older_than_the_claim_is_handed_back() {
    let mut f = with_comments(vec![rejection(
        "2026-11-16T10:00:00Z",
        "2026-11-16T10:00:00Z",
        PUSHED,
    )]);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::HandedBack);
    assert_eq!(f.sorted(), names(&[QUEUE]));
    assert_eq!(out.render().1, 0);
    // The answered verdict's comment outlived the label removal.
    assert_eq!(f.comments.as_ref().map(|(r, _)| r.len()), Some(1));
    // Retrying is not needed, and a second Doctor pass on the same state
    // (re-claimed, still no commit) completes the same way.
    let mut again = with_comments(vec![rejection(
        "2026-11-16T10:00:00Z",
        "2026-11-16T10:00:00Z",
        PUSHED,
    )]);
    assert_eq!(run(&mut again, PUSHED), Outcome::HandedBack);
}

/// A second rejection comment at the same head lands between the evidence
/// read and the re-check: the newest marker is now younger than the claim.
#[test]
fn records_a_new_same_sha_rejection_landing_mid_hand_back_races() {
    let mut f = with_comments(vec![rejection(
        "2026-11-16T10:00:00Z",
        "2026-11-16T10:00:00Z",
        PUSHED,
    )]);
    f.comment_after_changes_removal =
        Some(rejection("2026-11-16T12:30:00Z", "2026-11-16T12:30:00Z", PUSHED));
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]), "the new rejection's label is back");
    assert_eq!(out.render().1, EXIT_RACED);
}

/// A same-sha rejection written during the claim is never removed at all.
#[test]
fn records_a_same_sha_rejection_younger_than_the_claim_races_untouched() {
    let mut f = with_comments(vec![rejection(
        "2026-11-16T12:30:00Z",
        "2026-11-16T12:30:00Z",
        PUSHED,
    )]);
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert!(!f.writes().contains(&format!("remove {CHANGES}").as_str()));
    // So is one edited in place, whenever it was created.
    let mut f = with_comments(vec![rejection(
        "2026-11-16T10:00:00Z",
        "2026-11-16T12:30:00Z",
        PUSHED,
    )]);
    assert_eq!(run(&mut f, PUSHED), Outcome::Raced(vec![CHANGES.into()]));
    assert!(!f.writes().contains(&format!("remove {CHANGES}").as_str()));
}

/// The pushed-head path is unchanged: the answered rejection sits at an older
/// head, and one landing at the pushed head mid-write still races.
#[test]
fn records_the_pushed_head_path_still_hands_back_and_still_races() {
    let old = rejection("2026-11-16T10:00:00Z", "2026-11-16T10:00:00Z", OTHER);
    let mut f = with_comments(vec![old.clone()]);
    assert_eq!(run(&mut f, PUSHED), Outcome::HandedBack);
    assert_eq!(evidence(&f), vec!["rejected_at", "rejected_at"]);
    let mut f = with_comments(vec![old]);
    f.comment_after_changes_removal =
        Some(rejection("2026-11-16T12:30:00Z", "2026-11-16T12:30:00Z", PUSHED));
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec![CHANGES.into()]));
    assert_eq!(f.sorted(), names(&[CHANGES]));
}

/// The pure claim-time predicate: predates-and-unedited answers the verdict
/// being answered; at-claim, post-claim, edited, other-sha, approved-only and
/// timestamp-less records all fail closed to "fresh" or unreadable.
#[test]
fn the_pure_claim_time_check_answers_the_edge_cases() {
    let claim = chrono::DateTime::parse_from_rfc3339("2026-11-16T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let marker = |created: &str, updated: &str, sha: &str, verdict: &str| {
        json!({
            "body": format!("review\n\n<!-- loom:verdict-sha sha={sha} verdict={verdict} -->"),
            "created_at": created,
            "updated_at": updated,
        })
    };
    let old = marker("2026-11-16T10:00:00Z", "2026-11-16T10:00:00Z", PUSHED, "changes-requested");
    // Predates the claim, never edited: the verdict being answered.
    assert_eq!(rejection_precedes_claim(std::slice::from_ref(&old), PUSHED, claim), Some(true));
    // Created exactly at the claim time: not strictly before, so fresh.
    let at_claim =
        marker("2026-11-16T12:00:00Z", "2026-11-16T12:00:00Z", PUSHED, "changes-requested");
    assert_eq!(rejection_precedes_claim(&[at_claim], PUSHED, claim), Some(false));
    // Edited after creation: fresh even though it was created before the claim.
    let edited =
        marker("2026-11-16T10:00:00Z", "2026-11-16T13:00:00Z", PUSHED, "changes-requested");
    assert_eq!(rejection_precedes_claim(&[edited], PUSHED, claim), Some(false));
    // Two markers at the head, old then fresh: the newest one decides.
    let fresh = marker("2026-11-16T14:00:00Z", "2026-11-16T14:00:00Z", PUSHED, "changes-requested");
    assert_eq!(rejection_precedes_claim(&[old.clone(), fresh], PUSHED, claim), Some(false));
    // A newer approval does not answer for the rejection, but does not make
    // the older rejection unreadable either: the newest *rejection* decides.
    let approval = marker("2026-11-16T15:00:00Z", "2026-11-16T15:00:00Z", PUSHED, "approved");
    assert_eq!(rejection_precedes_claim(&[old.clone(), approval], PUSHED, claim), Some(true));
    // A marker for another SHA is ignored: no marker at PUSHED is unreadable.
    let other = marker("2026-11-16T10:00:00Z", "2026-11-16T10:00:00Z", OTHER, "changes-requested");
    assert_eq!(rejection_precedes_claim(&[other], PUSHED, claim), None);
    // A record without timestamps fails closed.
    let bare = json!({
        "body": format!("<!-- loom:verdict-sha sha={PUSHED} verdict=changes-requested -->"),
    });
    assert_eq!(rejection_precedes_claim(&[bare], PUSHED, claim), None);
    // An unparsable timestamp fails closed.
    let bad = marker("not-a-date", "2026-11-16T10:00:00Z", PUSHED, "changes-requested");
    assert_eq!(rejection_precedes_claim(&[bad], PUSHED, claim), None);
}

// --- the pushed head (#16102): the forge-confirmed head the step's record
// journals, reported through `Forge::pushed_head` --------------------------------

/// The outcomes reached only past the head check report the head a read
/// returned, in the forge's spelling: it string-equals the `--sha` a verdict
/// journals, never the agent's `--expected-head-sha` casing.
#[test]
fn a_handed_back_pr_reports_the_re_read_head_as_the_pushed_one() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    assert_eq!(run(&mut f, &PUSHED.to_uppercase()), Outcome::HandedBack);
    assert_eq!(f.confirmed, vec![PUSHED], "the forge's head, not the expected one's case");
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_add = vec!["loom:pr"];
    let out = run(&mut f, PUSHED);
    assert_eq!(out, Outcome::Raced(vec!["loom:pr".into()]));
    assert_eq!(f.confirmed, vec![PUSHED], "a race is still past the head check");
}

/// `AlreadyAdvanced` passed the head check on the pre-read; the release's
/// re-read only confirms the claim. A head that moved in between is a later
/// push, never the repaired one.
#[test]
fn an_already_advanced_pr_reports_the_pre_read_head_however_the_release_read_moves() {
    let mut f = Fake::new(&[CLAIM, QUEUE], PUSHED);
    assert_eq!(run(&mut f, PUSHED), Outcome::AlreadyAdvanced(vec![QUEUE.into()]));
    assert_eq!(f.confirmed, vec![PUSHED]);
    let mut f = Fake::new(&[CLAIM, QUEUE], PUSHED);
    f.head_by_read = vec![PUSHED, OTHER];
    assert_eq!(run(&mut f, PUSHED), Outcome::AlreadyAdvanced(vec![QUEUE.into()]));
    assert_eq!(f.confirmed, vec![PUSHED], "the confirmed head, not the later read's");
}

/// Nothing is a pushed head when none was confirmed: no head check ran
/// (`ClaimLost`), the head is not the pushed SHA (`HeadMoved`, before or
/// during the write), or the hand-back failed.
#[test]
fn no_pushed_head_is_reported_when_the_head_was_not_confirmed_or_nothing_held() {
    let mut f = Fake::new(&[CHANGES], PUSHED);
    assert_eq!(run(&mut f, PUSHED), Outcome::ClaimLost);
    assert!(f.confirmed.is_empty());
    let mut f = Fake::new(&[CHANGES, CLAIM], OTHER);
    assert_eq!(run(&mut f, PUSHED), Outcome::HeadMoved(OTHER.into()));
    assert!(f.confirmed.is_empty());
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.head_after_add = Some(OTHER);
    assert!(matches!(run(&mut f, PUSHED), Outcome::HeadMoved(_)));
    assert!(f.confirmed.is_empty(), "the re-read found another head");
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.fail_add = true;
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
    assert!(f.confirmed.is_empty());
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.reads_fail_from = Some(1);
    assert!(matches!(run(&mut f, PUSHED), Outcome::Failed(_)));
    assert!(f.confirmed.is_empty());
}

/// A head the re-read confirmed on a hand-back that then did not hold: the
/// forge is told the head (it was), and the `Failed` outcome keeps it from
/// being journaled as a hand-back that held (#17555: it is journaled as
/// `handback_failed`).
#[test]
fn a_confirmed_head_on_a_failed_hand_back_is_not_at_the_pushed_head() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_add = vec!["loom:pr"];
    f.fail_remove = vec![CLAIM];
    let out = run(&mut f, PUSHED);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    assert_eq!(f.confirmed, vec![PUSHED], "the re-read did confirm the head");
    assert!(!out.at_pushed_head());
}

// --- the step's record (#17555): hand-back -> journal -> `doctor_step_v1` ------

/// The record one Doctor step on PR 77 ends with after `calls` hand-backs on
/// `f`, wired the way production wires them: each call is its own process,
/// so only that call's confirmed head reaches the verb's journal write; the
/// journal opens with the claim the agent `gh` front saw; and the session's
/// last line is `class=verdict reason=fixed`. Returns the outcomes too.
fn doctor_record(
    f: &mut Fake,
    calls: usize,
) -> (Vec<Outcome>, crate::telemetry::kinds::pass::PassVerdictRecord) {
    use crate::observability::pick_journal::{self, Journal, JournalEntry};
    use crate::observability::step_verdict::{self, refusals::RefusalStore};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j.jsonl");
    pick_journal::set_test_journal(Some(path.clone()));
    let mut outcomes = Vec::new();
    for _ in 0..calls {
        let seen = f.confirmed.len();
        let out = run(f, PUSHED);
        let confirmed = f.confirmed[seen..].last().cloned();
        crate::cli::forge_verdict_cmd::journal_handback(77, &out, confirmed.as_deref(), false);
        outcomes.push(out);
    }
    pick_journal::set_test_journal(None);
    let mut entries = vec![JournalEntry::Act {
        at: Utc::now(),
        number: 77,
        action: "claimed".to_string(),
    }];
    entries.extend(pick_journal::parse(&std::fs::read_to_string(&path).unwrap_or_default()));
    let journal = Journal {
        entries,
        front_expected: true,
        read: true,
    };
    let source = step_verdict::Source::Step(step_verdict::StepSource {
        sweep_id: "step-doctor-77-1".to_string(),
        step: crate::step_role::StepRole::Doctor,
        item: 77,
        log_text: Some(
            "LOOM_STEP_OUTCOME role=doctor target=77 class=verdict reason=fixed\n".to_string(),
        ),
        hold_auth_before: None,
    });
    let ctx = step_verdict::Context {
        role: "doctor",
        repo: "acme/app",
        host: "host-a",
        now: Utc::now(),
    };
    let mut records =
        step_verdict::records_for(&ctx, &source, Some(&journal), &mut RefusalStore::default());
    assert_eq!(records.len(), 1, "{records:?}");
    (outcomes, records.remove(0))
}

/// `(class, reason, ledger_class, ledger_reason)` of a record.
fn row(r: &crate::telemetry::kinds::pass::PassVerdictRecord) -> [Option<&str>; 4] {
    [
        r.step.class.as_deref(),
        r.reason.as_deref(),
        r.step.ledger_class.as_deref(),
        r.step.ledger_reason.as_deref(),
    ]
}

const FIXED: [Option<&str>; 4] = [
    Some("verdict"),
    Some("fixed_pushed"),
    Some("verdict"),
    Some("fixed"),
];

/// #17555, the 2AMLogic/2am#9241 row (sweep `step-doctor-9241-1796334684`,
/// 2026-12-03 21:58Z). Every write of the first hand-back lands; its
/// verifying re-read is at the pushed head and still lists the claim, so it
/// answers `FAILED ... still carries loom:treating`. The retry the role
/// prescribes finds the claim gone and answers `CLAIM-LOST` before any head
/// check. The step still ends `fixed`, and its record must name the pushed
/// head: the first call confirmed it, and nothing after it can.
#[test]
fn a_hand_back_that_landed_behind_a_lagging_re_read_still_names_the_repaired_head() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.lagging_reads = vec![(2, CLAIM)];
    let (outcomes, record) = doctor_record(&mut f, 2);
    assert_eq!(
        outcomes,
        vec![
            Outcome::Failed(format!("the hand-back did not hold: still carries {CLAIM}")),
            Outcome::ClaimLost,
        ]
    );
    assert_eq!(outcomes[0].render().1, EXIT_FAILED, "the failure is still the answer");
    assert_eq!(f.sorted(), names(&[QUEUE]), "every write of the first call landed");
    assert_eq!(
        f.writes(),
        vec![
            format!("add {QUEUE}"),
            format!("remove {CHANGES}"),
            format!("remove {CLAIM}")
        ],
        "the retry wrote nothing"
    );
    assert_eq!(f.confirmed, vec![PUSHED], "and confirmed no head of its own");
    assert_eq!(row(&record), FIXED);
    assert_eq!(record.step.head_sha.as_deref(), Some(PUSHED));
    assert_eq!(PUSHED.len(), 40);
    assert!(!record.applied, "no hand-back held by the verb's own account");
}

/// The no-push case, separately (#13936): a same-SHA hand-back that held
/// names no head and says it held, which is what tells its record from one
/// with no hand-back behind it. The same lag on it leaves neither: nothing
/// was pushed, and by the verb's account nothing held.
#[test]
fn a_same_sha_hand_back_record_names_no_head_and_says_whether_it_held() {
    let same_sha = || {
        let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
        f.rejected = Some(true);
        f.precedes_claim = Some(true);
        f
    };
    let (outcomes, record) = doctor_record(&mut same_sha(), 1);
    assert_eq!(outcomes, vec![Outcome::HandedBack]);
    assert_eq!(row(&record), FIXED);
    assert_eq!(record.step.head_sha, None, "no push, no repaired head");
    assert!(record.applied, "the hand-back held");

    let mut f = same_sha();
    f.lagging_reads = vec![(2, CLAIM)];
    let (outcomes, record) = doctor_record(&mut f, 2);
    assert!(matches!(outcomes[0], Outcome::Failed(_)), "{outcomes:?}");
    assert_eq!(outcomes[1], Outcome::ClaimLost);
    assert!(f.confirmed.is_empty());
    assert_eq!(row(&record), FIXED);
    assert_eq!(record.step.head_sha, None);
    assert!(!record.applied);
}

/// The two ends of the same table: a pushed hand-back that held is linked
/// and applied, and a step that ran no hand-back at all still reads
/// `verdict` / `fixed` to the ledger, on its claim write alone.
#[test]
fn a_held_hand_back_is_applied_and_a_claim_alone_still_reads_as_a_ledger_verdict() {
    let (outcomes, record) = doctor_record(&mut Fake::new(&[CHANGES, CLAIM], PUSHED), 1);
    assert_eq!(outcomes, vec![Outcome::HandedBack]);
    assert_eq!(row(&record), FIXED);
    assert_eq!(record.step.head_sha.as_deref(), Some(PUSHED));
    assert!(record.applied);

    let (outcomes, record) = doctor_record(&mut Fake::new(&[CHANGES, CLAIM], PUSHED), 0);
    assert!(outcomes.is_empty());
    assert_eq!(row(&record), FIXED, "the claim is the only write on the PR");
    assert_eq!(record.step.head_sha, None);
    assert!(!record.applied);
}

/// The existing confirmed-head-on-failure fixture, read through to the
/// record: a hand-back that genuinely did not hold (a verdict raced it and
/// the claim's removal failed) still pushed its commit, so the record names
/// the head, and nothing says the hand-back held.
#[test]
fn a_hand_back_that_did_not_hold_names_the_head_and_is_not_applied() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.after_add = vec!["loom:pr"];
    f.fail_remove = vec![CLAIM];
    let (outcomes, record) = doctor_record(&mut f, 1);
    assert!(matches!(outcomes[0], Outcome::Failed(_)), "{outcomes:?}");
    assert!(f.labels.iter().any(|l| l == CLAIM), "the claim is stuck");
    assert_eq!(record.step.head_sha.as_deref(), Some(PUSHED));
    assert!(!record.applied);
}

/// #13936: a same-SHA hand-back pushed nothing, so there is no repaired head
/// to name, even though the head check passed.
#[test]
fn a_same_sha_hand_back_reports_no_pushed_head() {
    let mut f = Fake::new(&[CHANGES, CLAIM], PUSHED);
    f.rejected = Some(true);
    f.precedes_claim = Some(true);
    assert_eq!(run(&mut f, PUSHED), Outcome::HandedBack);
    assert!(f.confirmed.is_empty(), "no push, no repaired head");
    let mut f = with_comments(vec![rejection(
        "2026-11-16T10:00:00Z",
        "2026-11-16T10:00:00Z",
        PUSHED,
    )]);
    assert_eq!(run(&mut f, PUSHED), Outcome::HandedBack);
    assert!(f.confirmed.is_empty());
}

/// The outcomes that journal a head, and the ones that never do.
#[test]
fn only_the_outcomes_past_the_head_check_are_at_the_pushed_head() {
    for at in [
        Outcome::HandedBack,
        Outcome::HeldReview,
        Outcome::AlreadyAdvanced(vec![QUEUE.into()]),
        Outcome::Raced(vec!["loom:pr".into()]),
    ] {
        assert!(at.at_pushed_head(), "{at:?}");
    }
    let io = std::io::Error::other("read-only");
    for not in [
        Outcome::NoHeldReview,
        Outcome::ClaimLost,
        Outcome::HeadMoved(PUSHED.into()),
        Outcome::Failed("x".into()),
        lock_held_outcome(7, Some(std::time::Duration::from_secs(41)), std::time::Duration::ZERO),
        lock_unavailable_outcome(7, std::path::Path::new("/x"), &io),
    ] {
        assert!(!not.at_pushed_head(), "{not:?}");
    }
}

#[test]
fn grant_handback_pins_the_verified_head_before_releasing_for_review() {
    let head = "a".repeat(40);
    let mut f = Fake::new(&[CHANGES, CLAIM], &head);
    f.grant_receipt = Some(Ok(()));
    assert_eq!(run(&mut f, &head), Outcome::HandedBack);
    assert_eq!(f.writes()[0], format!("record grant head {head}"));

    let mut failed = Fake::new(&[CHANGES, CLAIM], &head);
    failed.grant_receipt = Some(Err("receipt unavailable".into()));
    assert_eq!(run(&mut failed, &head), Outcome::Failed("receipt unavailable".into()));
    assert_eq!(failed.writes(), vec![format!("record grant head {head}")]);
    assert!(matches!(run(&mut failed, &"b".repeat(40)), Outcome::HeadMoved(_)));
    assert_eq!(
        failed
            .calls
            .iter()
            .filter(|c| c.starts_with("record grant"))
            .count(),
        1
    );
}
