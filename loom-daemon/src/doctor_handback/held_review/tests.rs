use super::*;
use crate::champion_hold::standing_hold;
use serde_json::json;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// A Champion hold notice as the forge lists it, recording `head`.
fn notice(id: u64, kind: HoldKind, head: &str) -> Value {
    let marker = match kind {
        HoldKind::CriticalFile => champion_hold::CRITICAL_FILE_HOLD_MARKER,
        HoldKind::MergeRisk => champion_hold::MERGE_RISK_HOLD_MARKER,
        HoldKind::Ratification => champion_hold::ratification::HOLD_MARKER,
    };
    comment(id, "fleet[bot]", &format!("{marker}\n<!-- champion:hold-state head={head} -->"))
}

fn comment(id: u64, login: &str, body: &str) -> Value {
    json!({"id":id,"user":{"login":login},"body":body})
}

/// The reason-only park record a `kind` hold appends to the PR body.
fn park(kind: HoldKind) -> String {
    format!(
        "<!-- loom:park Blocked by: (unstated) by=champion reason=\"{}\" -->",
        kind.reason()
    )
}

struct Fixture {
    labels: Vec<String>,
    head: String,
    trusted: Vec<Value>,
    park: String,
    owner: bool,
    changed: bool,
    idle: bool,
    fail_remove: bool,
    race: Option<Value>,
    writes: Vec<String>,
    final_snapshot: Option<Snapshot>,
    /// The heads [`Forge::pushed_head`] reported, in order.
    confirmed: Vec<String>,
}

impl Fixture {
    fn new(kind: HoldKind) -> Self {
        Self {
            labels: [APPROVED, BLOCKED, CLAIM].map(String::from).to_vec(),
            head: B.into(),
            trusted: vec![
                json!({"id":1,"body":format!("<!-- loom:verdict-sha sha={A} verdict=approved -->")}),
                notice(2, kind, A),
            ],
            park: park(kind),
            owner: true,
            changed: true,
            idle: true,
            fail_remove: false,
            race: None,
            writes: Vec::new(),
            final_snapshot: None,
            confirmed: Vec::new(),
        }
    }
}

impl Forge for Fixture {
    fn observe(&mut self, mode: Mode) -> Option<Observation> {
        Some(Observation {
            snapshot: Snapshot {
                labels: self.labels.clone(),
                head_sha: self.head.clone(),
            },
            park_body: self.park.clone(),
            trusted: self.trusted.clone(),
            can_act: self.owner == (mode == Mode::Doctor),
            thrash_heads: champion_hold::review_thrash::DEFAULT_HEADS,
        })
    }

    fn content_changed(&mut self, _: &Intent, _: &str) -> Option<bool> {
        Some(self.changed)
    }

    fn record(&mut self, intent: &Intent) -> bool {
        self.trusted.push(json!({"id":3,"body":intent.body()}));
        self.writes.push("intent".into());
        true
    }

    fn ensure_idle(&mut self) -> bool {
        self.idle
    }

    fn add(&mut self, label: &str) -> bool {
        self.writes.push(format!("+{label}"));
        self.labels.push(label.into());
        if let Some(race) = self.race.take() {
            self.trusted.push(race);
        }
        true
    }

    fn remove(&mut self, label: &str) -> bool {
        if label == APPROVED && self.fail_remove {
            return false;
        }
        self.writes.push(format!("-{label}"));
        self.labels.retain(|candidate| candidate != label);
        true
    }

    fn snapshot(&mut self) -> Option<Snapshot> {
        Some(self.final_snapshot.take().unwrap_or_else(|| Snapshot {
            labels: self.labels.clone(),
            head_sha: self.head.clone(),
        }))
    }

    fn pushed_head(&mut self, head: &str) {
        self.confirmed.push(head.to_string());
    }
}

#[test]
fn verified_held_repairs_take_the_existing_judge_queue_with_the_hold_intact() {
    for kind in [
        HoldKind::Ratification,
        HoldKind::MergeRisk,
        HoldKind::CriticalFile,
    ] {
        let mut forge = Fixture::new(kind);
        // The targeted critical-file incident has the trusted hold marker
        // and the label, with no body park record.
        if kind == HoldKind::CriticalFile {
            forge.park.clear();
        }
        assert!(matches!(
            super::super::decide(forge.snapshot().as_ref(), B),
            super::super::Plan::AlreadyAdvanced(_)
        ));
        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Requeued);
        assert_eq!(
            forge.writes,
            [
                "intent",
                "+loom:review-requested",
                "-loom:pr",
                "-loom:treating"
            ]
        );
        let trusted = crate::comment_trust::records::bodies(&forge.trusted);
        assert_eq!(standing_hold(&trusted), Some(kind));
        assert!(champion_hold::judge_may_review(&forge.labels, &trusted));
        assert_eq!(forge.labels, [BLOCKED, QUEUE]);
    }
}

/// #18136: Champion can recheck a hold after a second approval of the same
/// head and leave no new record. The repair of that head still goes to Judge.
/// A rejection after the notice still refuses it.
#[test]
fn a_second_approval_of_the_held_head_keeps_the_repair_routable() {
    let verdict = |id: u64, head: &str, verdict: &str| json!({"id":id,"body":format!("<!-- loom:verdict-sha sha={head} verdict={verdict} -->")});
    let approved = || verdict(10, A, "approved");
    let rejected = || verdict(11, A, "changes-requested");
    for kind in [
        HoldKind::Ratification,
        HoldKind::MergeRisk,
        HoldKind::CriticalFile,
    ] {
        for (later, routed) in [
            (vec![approved()], true),
            (vec![rejected(), approved()], true),
            (vec![approved(), rejected()], false),
            (vec![approved(), verdict(13, C, "approved")], false),
        ] {
            let mut forge = Fixture::new(kind);
            forge.trusted.extend(later.clone());
            let outcome = route(&mut forge, Mode::Doctor, B);
            if routed {
                assert_eq!(outcome, Outcome::Requeued, "{kind:?} {later:?}");
                assert_eq!(forge.labels, [BLOCKED, QUEUE]);
                let trusted = crate::comment_trust::records::bodies(&forge.trusted);
                assert_eq!(standing_hold(&trusted), Some(kind));
            } else {
                assert_eq!(outcome, Outcome::Ineligible, "{kind:?} {later:?}");
                assert!(forge.writes.is_empty());
            }
        }
    }
}

/// #18136: a release Champion has yet to record refuses the repair only when
/// it releases the hold under that hold's own rule. Ratification takes an
/// explicit hold clear from a person, merge-risk its wider phrase list, and a
/// critical-file hold no comment at all (#9016: its release is the label).
#[test]
fn each_hold_kind_applies_its_own_release_rule_to_the_hand_back() {
    use HoldKind::{CriticalFile, MergeRisk, Ratification};
    for (author, body, releases) in [
        ("maintainer", "lift this hold: fine", &[Ratification, MergeRisk][..]),
        ("maintainer", "clear the hold", &[Ratification, MergeRisk]),
        ("maintainer", "ok to merge", &[MergeRisk]),
        ("fleet[bot]", "clear the hold", &[MergeRisk]),
        ("maintainer", "do not clear the hold yet", &[]),
    ] {
        for kind in [Ratification, MergeRisk, CriticalFile] {
            for approved_again in [false, true] {
                let mut forge = Fixture::new(kind);
                forge.trusted.push(comment(10, author, body));
                if approved_again {
                    forge.trusted.push(comment(
                        11,
                        "fleet[bot]",
                        &format!("<!-- loom:verdict-sha sha={A} verdict=approved -->"),
                    ));
                }
                let outcome = route(&mut forge, Mode::Doctor, B);
                if releases.contains(&kind) {
                    assert_eq!(outcome, Outcome::Ineligible, "{kind:?} {author}: {body}");
                    assert!(forge.writes.is_empty());
                    assert_eq!(forge.labels, [APPROVED, BLOCKED, CLAIM]);
                } else {
                    assert_eq!(outcome, Outcome::Requeued, "{kind:?} {author}: {body}");
                    assert_eq!(forge.labels, [BLOCKED, QUEUE]);
                }
            }
        }
    }
}

/// #18136: each Champion hold appends its own park record, so a PR under two
/// holds carries two. Both are accepted while trusted notices at the approved
/// head back them. Any other park still fences the repair.
#[test]
fn coexisting_champion_holds_route_one_repair_and_all_stay_in_force() {
    use HoldKind::{CriticalFile, MergeRisk, Ratification};
    let held_by = |first: HoldKind, second: HoldKind| {
        let mut forge = Fixture::new(first);
        forge.trusted.push(notice(3, second, A));
        forge.park = format!("{}\n{}", park(first), park(second));
        forge
    };
    for (first, second) in [
        (MergeRisk, Ratification),
        (Ratification, MergeRisk),
        (CriticalFile, Ratification),
        (MergeRisk, CriticalFile),
    ] {
        let mut forge = held_by(first, second);
        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Requeued, "{first:?} {second:?}");
        assert_eq!(
            forge.writes,
            [
                "intent",
                "+loom:review-requested",
                "-loom:pr",
                "-loom:treating"
            ]
        );
        assert_eq!(forge.labels, [BLOCKED, QUEUE]);
        let trusted = crate::comment_trust::records::bodies(&forge.trusted);
        for kind in [first, second] {
            assert!(standing_notice(&trusted, kind).is_some(), "{kind:?}");
        }
    }
    // Ratification binds: `ok to merge` releases only the merge-risk hold
    // beside it, and a hold clear goes to Champion first.
    for (body, outcome) in [
        ("ok to merge", Outcome::Requeued),
        ("lift this hold: fine", Outcome::Ineligible),
    ] {
        let mut forge = held_by(MergeRisk, Ratification);
        forge.trusted.push(comment(4, "maintainer", body));
        assert_eq!(route(&mut forge, Mode::Doctor, B), outcome, "{body}");
    }
    // Even a recognized reason cannot turn an independent park into a hold.
    for extra in [
        park(MergeRisk).replace("by=champion", "by=human"),
        park(MergeRisk).replace("(unstated)", "#7"),
        park(MergeRisk).replace("by=champion", "by=champion transient=capacity"),
        park(CriticalFile),
    ] {
        let mut forge = held_by(MergeRisk, Ratification);
        forge.park = format!("{}\n{extra}", forge.park);
        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Ineligible, "{extra}");
        assert!(forge.writes.is_empty());
    }
    // A clear marker alone is no evidence that Champion wrote the park.
    let mut forge = held_by(MergeRisk, Ratification);
    forge.trusted[1] = comment(2, "fleet[bot]", champion_hold::MERGE_RISK_CLEARED_MARKER);
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Ineligible);
    assert!(forge.writes.is_empty());
}

/// #18136: the body keeps older Champion records. Only a standing notice at
/// the approved head can identify the repair, even if an older hold is stricter.
#[test]
fn historical_champion_parks_do_not_bind_the_repair_to_an_old_notice() {
    use HoldKind::{CriticalFile, MergeRisk, Ratification};
    for (older, end, current) in [
        (MergeRisk, None, Ratification),
        (MergeRisk, Some(champion_hold::MERGE_RISK_CLEARED_MARKER), Ratification),
        (Ratification, Some(champion_hold::ratification::RELEASED_MARKER), MergeRisk),
        (CriticalFile, None, MergeRisk),
    ] {
        let mut forge = Fixture::new(current);
        forge.park = format!("{}\n{}", park(older), park(current));
        forge.trusted = vec![notice(1, older, C)];
        if let Some(marker) = end {
            forge.trusted.push(comment(2, "fleet[bot]", marker));
        }
        forge.trusted.push(comment(
            3,
            "fleet[bot]",
            &format!("<!-- loom:verdict-sha sha={A} verdict=approved -->"),
        ));
        forge.trusted.push(notice(4, current, A));
        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Requeued, "{older:?} {end:?}");
        assert_eq!(forge.labels, [BLOCKED, QUEUE]);
        assert_eq!(
            forge.writes,
            [
                "intent",
                "+loom:review-requested",
                "-loom:pr",
                "-loom:treating"
            ]
        );
        let trusted = crate::comment_trust::records::bodies(&forge.trusted);
        assert!(trusted
            .last()
            .unwrap()
            .starts_with(&format!("{PREFIX}from={A} to={B} hold=4 -->")));
        assert_eq!(standing_notice(&trusted, older).is_some(), end.is_none());
        assert!(standing_notice(&trusted, current).is_some());
    }
}

#[test]
fn a_pending_release_cannot_be_bypassed_by_selecting_another_head() {
    use HoldKind::{CriticalFile, MergeRisk, Ratification};
    for (older, current, phrase) in [
        (Ratification, CriticalFile, "lift this hold"),
        (CriticalFile, MergeRisk, "ok to merge"),
    ] {
        let mut forge = Fixture::new(current);
        forge.trusted.insert(0, notice(0, older, C));
        forge.trusted.push(comment(3, "maintainer", phrase));
        assert_eq!(
            route(&mut forge, Mode::Doctor, B),
            Outcome::Ineligible,
            "{older:?} {current:?}"
        );
        assert!(forge.writes.is_empty());
    }
}

/// #17167: a held approval whose last five reviewed heads each drew a
/// blocking verdict is not routed back to Judge — the thrash bound stops
/// Doctor here as the cycle cap does, with no cap record on the thread. The
/// approval and the hold stay as they are.
#[test]
fn a_thrashing_held_repair_is_not_routed_back_to_judge() {
    let rejected = |at: usize, head: String| {
        json!({"id": at, "body": format!(
            "<!-- loom:verdict-sha sha={head} verdict=changes-requested -->"
        )})
    };
    let blocked = |at: usize, head: &str| {
        json!({"id": at, "body": format!(
            "<!-- RATIFY-KEY: ee verdict=request-changes block=o/r#7 sha={head} reviewer=ee \
             date=2026-12-06T00:00:00Z -->"
        )})
    };
    let thread = || {
        let mut forge = Fixture::new(HoldKind::Ratification);
        let mut prior: Vec<Value> = (0..3).map(|n| rejected(n, format!("{n:040x}"))).collect();
        prior.append(&mut forge.trusted);
        forge.trusted = prior;
        forge
    };
    // Three rejected heads, the approved head A and a rejected current head
    // B: A is clear, so no streak, and the repair routes.
    let mut forge = thread();
    forge.trusted.push(blocked(10, B));
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Requeued);
    // The ee key rejected A too: five reviewed heads, each blocked.
    let mut forge = thread();
    forge.trusted.push(blocked(10, A));
    forge.trusted.push(blocked(11, B));
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Ineligible);
    assert!(forge.writes.is_empty());
    assert_eq!(forge.labels, [APPROVED, BLOCKED, CLAIM]);
}

#[test]
fn retry_after_the_queue_add_uses_the_same_intent_and_never_acts_with_a_peer() {
    let mut forge = Fixture::new(HoldKind::CriticalFile);
    forge.fail_remove = true;
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
    assert_eq!(forge.labels, [APPROVED, BLOCKED, CLAIM, QUEUE]);
    let trusted = crate::comment_trust::records::bodies(&forge.trusted);
    assert!(!champion_hold::judge_may_review(&forge.labels, &trusted));
    assert_eq!(route(&mut forge, Mode::Recover, B), Outcome::Ineligible);
    forge.owner = false;
    forge.fail_remove = false;
    forge.labels.retain(|label| label != CLAIM);
    assert_eq!(route(&mut forge, Mode::Recover, B), Outcome::Requeued);
    assert_eq!(route(&mut forge, Mode::Recover, B), Outcome::Ineligible);
    assert_eq!(forge.writes, ["intent", "+loom:review-requested", "-loom:pr"]);
    assert_eq!(forge.labels, [BLOCKED, QUEUE]);
}

#[test]
fn pending_ratification_handoff_keeps_the_approved_head_for_doctor_and_recovery() {
    for mode in [Mode::Doctor, Mode::Recover] {
        let mut forge = Fixture::new(HoldKind::Ratification);
        let hold = champion_hold::ratification::HOLD_MARKER;
        forge.trusted[1]["body"] = json!(format!(
            "{hold}\n<!-- champion:hold-state head={A} -->\n<!-- champion:ratification-doctor-pending -->"
        ));
        if mode == Mode::Recover {
            // Recovery resumes the intent recorded before the live Doctor stopped.
            forge.idle = false;
            assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
            assert_eq!(forge.writes, ["intent"]);
            forge.idle = true;
            forge.owner = false;
            forge.labels.retain(|label| label != CLAIM);
        }
        assert_eq!(route(&mut forge, mode, B), Outcome::Requeued, "{mode:?}");
        assert_eq!(forge.confirmed, [B]);
        assert_eq!(forge.labels, [BLOCKED, QUEUE]);
    }
}

#[test]
fn recovery_honors_the_recorded_repair_after_a_late_key_review() {
    for kind in [
        HoldKind::CriticalFile,
        HoldKind::MergeRisk,
        HoldKind::Ratification,
    ] {
        let mut forge = Fixture::new(kind);
        // Interrupt just after Doctor records its verified A-to-B handback.
        forge.idle = false;
        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
        assert_eq!(forge.writes, ["intent"]);
        forge.trusted.push(json!({"id":4,"body":format!(
            "<!-- RATIFY-KEY: market verdict=competitive block=o/r#7 sha={A} reviewer=market date=2026-12-03 -->"
        )}));
        forge.idle = true;
        forge.owner = false;
        forge.labels.retain(|label| label != CLAIM);
        assert_eq!(route(&mut forge, Mode::Recover, B), Outcome::Requeued, "{kind:?}");
        assert_eq!(forge.confirmed, [B]);
        assert_eq!(forge.labels, [BLOCKED, QUEUE]);
    }
}

#[test]
fn blocked_approval_with_no_exact_intent_is_never_recovered() {
    let mut forge = Fixture::new(HoldKind::CriticalFile);
    forge.owner = false;
    assert_eq!(route(&mut forge, Mode::Recover, B), Outcome::NoIntent);
    assert!(forge.writes.is_empty());
}

#[test]
fn released_foreign_equivalent_parked_moved_and_unauthorized_repairs_are_inert() {
    for case in [
        "release",
        "foreign",
        "equivalent",
        "operator",
        "frozen",
        "moved",
        "no-claim",
        "unanchored",
    ] {
        let mut forge = Fixture::new(HoldKind::CriticalFile);
        match case {
            "release" => forge
                .trusted
                .push(json!({"id":3,"body":champion_hold::CRITICAL_FILE_CLEARED_MARKER})),
            "foreign" => {
                forge.park =
                    "<!-- loom:park Blocked by: #7 by=builder reason=\"dependency\" -->".into()
            }
            "equivalent" => forge.changed = false,
            "operator" => forge.labels.push("loom:operator".into()),
            "frozen" => forge.labels.push("loom:frozen".into()),
            "moved" => forge.head = C.into(),
            "no-claim" => forge.labels.retain(|label| label != CLAIM),
            "unanchored" => {
                forge.trusted.pop();
            }
            _ => unreachable!(),
        }
        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Ineligible, "{case}");
        assert!(forge.writes.is_empty(), "{case}");
    }
}

#[test]
fn losing_ownership_of_a_qualifying_repair_is_retryable_and_writes_nothing() {
    let mut forge = Fixture::new(HoldKind::CriticalFile);
    forge.owner = false;
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
    assert!(forge.writes.is_empty(), "another Doctor's claim must not be touched");
}

#[test]
fn unreadable_or_occupied_merge_admission_leaves_the_hold_and_approval_in_place() {
    let mut forge = Fixture::new(HoldKind::CriticalFile);
    forge.idle = false;
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
    assert_eq!(forge.writes, ["intent"]);
    assert_eq!(forge.labels, [APPROVED, BLOCKED, CLAIM]);
}

#[test]
fn a_new_verdict_during_the_write_prevents_removing_approval() {
    let mut forge = Fixture::new(HoldKind::CriticalFile);
    forge.race =
        Some(json!({"id":4,"body":format!("<!-- loom:verdict-sha sha={B} verdict=approved -->")}));
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
    assert!(!forge.writes.iter().any(|op| op == "-loom:pr"));
    assert!(forge.labels.iter().any(|label| label == BLOCKED));
}

/// #16102: a requeued held repair reports the head its final read confirmed,
/// from a Doctor pass and from the recovery that finishes an interrupted one.
#[test]
fn a_requeued_held_repair_reports_the_confirmed_head() {
    for kind in [
        HoldKind::Ratification,
        HoldKind::MergeRisk,
        HoldKind::CriticalFile,
    ] {
        let mut forge = Fixture::new(kind);
        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Requeued, "{kind:?}");
        assert_eq!(forge.confirmed, [B], "{kind:?}");
    }
    let mut forge = Fixture::new(HoldKind::CriticalFile);
    forge.fail_remove = true;
    assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
    assert!(forge.confirmed.is_empty(), "interrupted after the queue add: no head reported");
    forge.owner = false;
    forge.fail_remove = false;
    forge.labels.retain(|label| label != CLAIM);
    assert_eq!(route(&mut forge, Mode::Recover, B), Outcome::Requeued);
    assert_eq!(forge.confirmed, [B]);
    let mut idle = Fixture::new(HoldKind::CriticalFile);
    idle.idle = false;
    assert_eq!(route(&mut idle, Mode::Doctor, B), Outcome::Interrupted);
    assert!(idle.confirmed.is_empty());
}

#[test]
fn a_held_repair_with_a_lagging_claim_read_keeps_the_confirmed_head() {
    for (head, confirmed) in [(B, &[B][..]), (C, &[][..])] {
        let mut forge = Fixture::new(HoldKind::CriticalFile);
        // The label removals landed, but the verification read still sees the claim.
        forge.final_snapshot = Some(Snapshot {
            labels: [BLOCKED, QUEUE, CLAIM].map(String::from).to_vec(),
            head_sha: head.into(),
        });

        assert_eq!(route(&mut forge, Mode::Doctor, B), Outcome::Interrupted);
        assert_eq!(forge.labels, [BLOCKED, QUEUE]);
        assert_eq!(forge.confirmed, confirmed);
        assert_eq!(
            super::super::decide(forge.snapshot().as_ref(), B),
            super::super::Plan::ClaimLost
        );
    }
}
