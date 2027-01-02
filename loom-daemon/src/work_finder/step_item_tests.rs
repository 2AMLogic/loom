//! Coverage for the step classifier (#11895).
//!
//! The table cases come from the shared fixture
//! `loom-daemon/tests/fixtures/step-item-classifier.json`, which a TypeScript
//! twin will pin too. What the fixture cannot express (the body adapters, the
//! trusted-comment markers, that every table row has a case) is tested here.

use super::*;
use crate::champion_hold::{
    CRITICAL_FILE_HOLD_MARKER, DOCTOR_CYCLE_CAP_MARKER, MERGE_RISK_HOLD_MARKER,
};
use crate::sweep_registry::park_hold::{
    render_hold_record, PRLESS_HOLD_REASON, QUARANTINE_HOLD_REASON,
};

/// The fixture, verbatim (`include_str!`: a moved fixture is a compile error).
const FIXTURE: &str = include_str!("../../tests/fixtures/step-item-classifier.json");

#[derive(serde::Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(serde::Deserialize)]
struct Case {
    name: String,
    inputs: Inputs,
    expected: Vec<Expected>,
}

#[derive(serde::Deserialize, Debug, PartialEq, Eq)]
struct Expected {
    issue: Option<u32>,
    pr: Option<u32>,
    state: ItemState,
    verdict: Verdict,
    #[serde(default)]
    lane: Lane,
    #[serde(default)]
    send_back: bool,
}

impl Expected {
    fn of(item: &Item) -> Self {
        Expected {
            issue: item.issue,
            pr: item.pr,
            state: item.state,
            verdict: item.verdict,
            lane: item.lane,
            send_back: item.send_back,
        }
    }
}

fn fixture() -> Fixture {
    serde_json::from_str(FIXTURE).expect("the shared step-item fixture parses")
}

#[test]
fn every_fixture_case_classifies_to_its_pinned_items() {
    for case in fixture().cases {
        let got: Vec<Expected> = classify(&case.inputs).iter().map(Expected::of).collect();
        assert_eq!(got, case.expected, "case: {}", case.name);
    }
}

/// Every step, every pass reason and every park kind appears in the fixture,
/// so a new table row cannot land without a case.
#[test]
fn the_fixture_covers_every_step_pass_and_park_kind() {
    let cases = fixture().cases;
    let verdicts: Vec<Verdict> = cases
        .iter()
        .flat_map(|c| c.expected.iter().map(|e| e.verdict))
        .collect();
    let steps = [
        Step::Curator,
        Step::CuratorKeepOrClose,
        Step::ChampionPromote,
        Step::ChampionReevaluate,
        Step::Builder,
        Step::Judge,
        Step::Doctor,
        Step::ChampionMerge,
        Step::ChampionHoldReevaluate,
        Step::ChampionTriage,
    ];
    for s in steps {
        assert!(verdicts.contains(&Verdict::Step(s)), "no fixture case for {s:?}");
    }
    let passes = [
        PassReason::Frozen,
        PassReason::Operator,
        PassReason::HardExclusion,
        PassReason::HostSkipLabel,
        PassReason::Claimed,
        PassReason::Queued,
        PassReason::SharedPr,
        PassReason::Sequenced,
        PassReason::Blocked,
        PassReason::CapabilityMissing,
        PassReason::Epic,
        PassReason::Proposal,
        // `NoStage` is only the defensive answer for an item with neither an
        // issue nor a PR (#12499: an unlabelled PR is a Champion triage now).
        PassReason::Draft,
    ];
    for p in passes {
        assert!(verdicts.contains(&Verdict::Pass(p)), "no fixture case for {p:?}");
    }
    let parks: Vec<ParkKind> = cases
        .iter()
        .flat_map(|c| c.inputs.issues.iter().map(|i| i.park))
        .collect();
    for k in [
        ParkKind::Dependency,
        ParkKind::Quarantine,
        ParkKind::PrlessHold,
        ParkKind::ChampionHold,
        ParkKind::Capability,
        ParkKind::Unstated,
    ] {
        assert!(parks.contains(&k), "no fixture case for park kind {k:?}");
    }
}

#[test]
fn steps_name_their_role_and_target() {
    assert_eq!(Step::CuratorKeepOrClose.role(), "curator");
    assert_eq!(Step::ChampionHoldReevaluate.role(), "champion");
    assert_eq!(Step::ChampionTriage.role(), "champion");
    assert!(Step::ChampionTriage.acts_on_pr(), "a triage works the PR");
    let inputs = Inputs {
        issues: vec![IssueInput {
            number: 7,
            labels: vec!["loom:building".into()],
            ..IssueInput::default()
        }],
        pulls: vec![PullInput {
            number: 70,
            labels: vec!["loom:pr".into()],
            body: Some("Closes #7".into()),
            same_repo: true,
            ..PullInput::default()
        }],
        ..Inputs::default()
    };
    let items = classify(&inputs);
    assert_eq!(items[0].step(), Some(Step::ChampionMerge));
    assert_eq!(items[0].target(), Some(70));
    let ready = classify(&Inputs {
        issues: vec![IssueInput {
            number: 8,
            labels: vec!["loom:issue".into()],
            ..IssueInput::default()
        }],
        ..Inputs::default()
    });
    assert_eq!(ready[0].target(), Some(8));
}

fn labels(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn sequenced_conflicting_follower_enters_the_doctor_draw_behind_a_held_parent() {
    use crate::step_dispatch::item_draw::{weigh, DrawInput, ItemWeights, WeighContext};

    let parent_branch = "feature/issue-10";
    let follower_labels = labels(&[SEQUENCED, CHANGES_REQUESTED, MERGE_CONFLICT]);
    let inputs = Inputs {
        issues: vec![IssueInput {
            number: 11,
            labels: labels(&[READY]),
            ..IssueInput::default()
        }],
        pulls: vec![
            PullInput {
                number: 20,
                labels: labels(&[APPROVED, "loom:blocked"]),
                head_ref: Some(parent_branch.into()),
                same_repo: true,
                markers: PullMarkers::from_trusted(&trusted(&[MERGE_RISK_HOLD_MARKER]), "o/r", 5),
                ..PullInput::default()
            },
            PullInput {
                number: 21,
                labels: follower_labels.clone(),
                body: Some("Closes #11".into()),
                head_ref: Some("feature/issue-11".into()),
                base_ref: Some(parent_branch.into()),
                same_repo: true,
                markers: PullMarkers::from_trusted(&trusted(&[]), "o/r", 21),
                ..PullInput::default()
            },
        ],
        ..Inputs::default()
    };
    let items = classify(&inputs);
    let parent = items.iter().find(|item| item.pr == Some(20)).unwrap();
    assert_eq!(parent.step(), Some(Step::ChampionHoldReevaluate));
    let follower = items.into_iter().find(|item| item.pr == Some(21)).unwrap();
    assert_eq!(follower.issue, Some(11));
    assert_eq!(follower.verdict, Verdict::Step(Step::Doctor));

    let draw = weigh(
        &[DrawInput {
            item: follower,
            labels: labels(&[READY]),
            host_constraint: crate::host_affinity::HostConstraint::default(),
            created_at: None,
            recheck_until: None,
            surface: None,
            stage_entry: None,
        }],
        &WeighContext {
            now: chrono::DateTime::UNIX_EPOCH,
            build_backoff_engaged: false,
            pool_exhausted_roles: Default::default(),
            parked_roles: Default::default(),
            host_id: "host-a".into(),
            workspace_idx: 0,
            cooldowns: Default::default(),
        },
        &ItemWeights::default(),
    );
    assert_eq!(draw.pool.len(), 1);
    assert_eq!(draw.pool[0].step, Step::Doctor);
    assert_eq!(draw.pool[0].target(), 21);
    assert_eq!(inputs.pulls[1].labels, follower_labels);
}

#[test]
fn sequencing_exception_preserves_follower_holds_and_requires_both_labels() {
    for extras in [
        &[][..],
        &[CHANGES_REQUESTED],
        &[MERGE_CONFLICT],
        &[APPROVED],
    ] {
        let pr = PullInput::default();
        let mut pr_labels = labels(&[SEQUENCED]);
        pr_labels.extend(labels(extras));
        assert_eq!(decide_pr(&pr, &pr_labels).1, Verdict::Pass(PassReason::Sequenced));
    }

    for (hold, comments, expected) in [
        ("loom:frozen", &[][..], Verdict::Pass(PassReason::Frozen)),
        ("loom:operator", &[][..], Verdict::Pass(PassReason::Operator)),
        ("loom:blocked", &[][..], Verdict::Pass(PassReason::Blocked)),
        ("loom:blocked", &[MERGE_RISK_HOLD_MARKER][..], Verdict::Step(Step::Doctor)),
        (
            "loom:blocked",
            &[MERGE_RISK_HOLD_MARKER, DOCTOR_CYCLE_CAP_MARKER][..],
            Verdict::Pass(PassReason::Blocked),
        ),
    ] {
        let items = classify(&Inputs {
            pulls: vec![PullInput {
                number: 21,
                labels: labels(&[SEQUENCED, CHANGES_REQUESTED, MERGE_CONFLICT, hold]),
                markers: PullMarkers::from_trusted(&trusted(comments), "o/r", 5),
                ..PullInput::default()
            }],
            ..Inputs::default()
        });
        assert_eq!(items[0].verdict, expected, "{hold} {comments:?}");
    }
}

/// #17167: a held PR whose last five reviewed heads each drew a blocking
/// verdict is not drawn for Doctor — the thrash bound, with no cap record on
/// the thread — and its markers carry the streak the gather's park pass
/// records. A head every reviewer approves ends the streak.
#[test]
fn a_thrashing_held_pr_passes_blocked_instead_of_drawing_doctor() {
    let shape = || labels(&[CHANGES_REQUESTED, "loom:blocked"]);
    let item = |markers: PullMarkers| {
        classify(&Inputs {
            pulls: vec![PullInput {
                number: 21,
                labels: shape(),
                markers,
                ..PullInput::default()
            }],
            ..Inputs::default()
        })
        .remove(0)
        .verdict
    };
    let key = |verdict: &str, head: usize| {
        format!(
            "<!-- RATIFY-KEY: ee verdict={verdict} block=o/r#21 sha={head:040x} \
             reviewer=ratification-ee date=2026-12-06T00:00:00Z -->"
        )
    };
    let mut comments = vec![format!("{MERGE_RISK_HOLD_MARKER}\nheld")];
    for head in 0..4 {
        comments.push(key("request-changes", head));
    }
    let markers = |comments: &[String]| {
        let bodies: Vec<&str> = comments.iter().map(String::as_str).collect();
        PullMarkers::from_trusted(&trusted(&bodies), "o/r", 21)
    };
    assert_eq!(item(markers(&comments)), Verdict::Step(Step::Doctor), "four blocked heads");

    comments.push(key("request-changes", 4));
    let read = markers(&comments);
    assert!(read.champion_hold && read.doctor_cycle_capped);
    assert_eq!(read.thrash_record_due.as_ref().map(|t| t.heads.len()), Some(5));
    assert_eq!(item(read), Verdict::Pass(PassReason::Blocked), "five: Doctor is not drawn");

    // The record stands: nothing more is owed, and a later approving head
    // does not undo the cap the record is.
    let thrash = markers(&comments).thrash_record_due.clone().unwrap();
    comments.push(thrash.cap_comment());
    let read = markers(&comments);
    assert!(read.doctor_cycle_capped && read.thrash_record_due.is_none());
    comments.push(key("approve", 5));
    assert!(markers(&comments).doctor_cycle_capped);

    // Without the record, the approving head ends the streak.
    comments.pop();
    comments.pop();
    comments.push(key("approve", 5));
    let read = markers(&comments);
    assert!(read.champion_hold && !read.doctor_cycle_capped && read.thrash_record_due.is_none());
    assert_eq!(item(read), Verdict::Step(Step::Doctor));
}

/// #17037: the Doctor repair of a verified Champion hold is drawn while the
/// hold is the newest park in the PR body, and passes `blocked` once a newer
/// reason-only park record (an operator's `by=human` park) supersedes it.
#[test]
fn a_park_newer_than_the_champion_hold_passes_the_pr_instead_of_drawing_doctor() {
    let rec = |by: &str, at: &str, reason: &str| {
        crate::park_record::render_park(&[], Some(by), Some(at), Some(reason))
    };
    let champion = rec(
        crate::champion_hold::HOLD_BY,
        "2026-11-30T22:59:34Z",
        "champion ratification hold",
    );
    let human = rec("human", "2026-12-05T04:27:21Z", "parked until after the Run 3 GDS");
    let superseded = format!("A change.\n\n{champion}\n\n{human}\n");
    let alone = format!("A change.\n\n{champion}\n");
    for (body, state, verdict) in [
        (Some(alone), ItemState::Held, Verdict::Step(Step::Doctor)),
        // A body that could not be read: the trusted marker alone decides.
        (None, ItemState::Held, Verdict::Step(Step::Doctor)),
        (Some(superseded), ItemState::Blocked, Verdict::Pass(PassReason::Blocked)),
    ] {
        let items = classify(&Inputs {
            pulls: vec![PullInput {
                number: 640,
                labels: labels(&[CHANGES_REQUESTED, "loom:blocked"]),
                body,
                markers: PullMarkers::from_trusted(&trusted(&[MERGE_RISK_HOLD_MARKER]), "o/r", 640),
                ..PullInput::default()
            }],
            ..Inputs::default()
        });
        assert_eq!((items[0].state, items[0].verdict), (state, verdict));
    }
}

/// #17037: a PR a Judge parked for a cancelled check — `loom:review-requested`
/// beside `loom:blocked` and the `by=judge` park record — passes `blocked`, so
/// the evidence that parked it cannot redraw Judge.
#[test]
fn a_pr_parked_for_a_cancelled_check_is_not_drawn_for_review() {
    let record = crate::park_record::render_park(
        &[],
        Some("judge"),
        Some("2026-12-04T10:51:00Z"),
        Some(
            "CI check design netlist checks cancelled at head 333333333333; the one rerun \
             allowed for this head did not replace it",
        ),
    );
    let items = classify(&Inputs {
        pulls: vec![PullInput {
            number: 744,
            labels: labels(&[REVIEW_REQUESTED, "loom:blocked"]),
            body: Some(format!("A change.\n\n{record}\n")),
            ..PullInput::default()
        }],
        ..Inputs::default()
    });
    assert_eq!(
        (items[0].state, items[0].verdict),
        (ItemState::Blocked, Verdict::Pass(PassReason::Blocked))
    );
}

#[test]
fn park_kind_reads_each_record_kind_from_the_body() {
    let blocked = labels(&["loom:curated", "loom:blocked"]);
    let at = "2026-10-14T00:00:00Z";
    let dep = "<!-- loom:park Blocked by: #8322 by=curator at=2026-10-14T00:00:00Z -->";
    // A fast-fail park writes the quarantine's own record (#11854).
    let quarantine = render_hold_record(QUARANTINE_HOLD_REASON, at);
    let prless = render_hold_record(PRLESS_HOLD_REASON, at);
    let champion = r#"<!-- loom:park Blocked by: (unstated) by=champion reason="champion merge-risk hold" -->"#;
    let unstated = r#"<!-- loom:park Blocked by: (unstated) by=guide reason="waiting" -->"#;
    assert_eq!(park_kind(&blocked, Some(dep)), ParkKind::Dependency);
    assert_eq!(park_kind(&blocked, Some(&quarantine)), ParkKind::Quarantine);
    assert_eq!(park_kind(&blocked, Some(&prless)), ParkKind::PrlessHold);
    assert_eq!(park_kind(&blocked, Some(champion)), ParkKind::ChampionHold);
    assert_eq!(park_kind(&blocked, Some(unstated)), ParkKind::Unstated);
    assert_eq!(park_kind(&blocked, Some("no record")), ParkKind::None);
    assert_eq!(park_kind(&blocked, None), ParkKind::None);
    // A hold beside a dependency record keeps the hold's kind: fail closed.
    let both = format!("{dep}\n{quarantine}");
    assert_eq!(park_kind(&blocked, Some(&both)), ParkKind::Quarantine);
}

#[test]
fn park_kind_and_capabilities_read_a_capability_only_park() {
    let blocked = labels(&["loom:issue", "loom:blocked"]);
    let body = "<!-- loom:capability=host-sudo -->\nneeds root";
    assert_eq!(park_kind(&blocked, Some(body)), ParkKind::Capability);
    assert_eq!(declared_capabilities(body), vec!["host-sudo".to_string()]);
    // An unknown value is no declaration: nothing can hold it.
    assert!(declared_capabilities("<!-- loom:capability=host-sud -->").is_empty());
    // A named blocker beside the marker is a dependency park, not the lane.
    let named = "<!-- loom:capability=host-sudo -->\n\
                 <!-- loom:park Blocked by: #12 by=builder at=2026-10-14T00:00:00Z -->";
    assert_eq!(park_kind(&blocked, Some(named)), ParkKind::Dependency);
    // A hold record beside capability markers keeps the hold's kind.
    let held =
        format!("{body}\n{}", render_hold_record(QUARANTINE_HOLD_REASON, "2026-10-14T00:00:00Z"));
    assert_eq!(park_kind(&blocked, Some(&held)), ParkKind::Quarantine);
}

/// #17963: a marker on an unblocked `loom:issue` constrains where the Builder
/// step lands, it does not park the item.
#[test]
fn an_unblocked_item_with_a_marker_is_drawn_where_the_host_holds_the_capability() {
    let marked = IssueInput {
        number: 11,
        labels: labels(&["loom:issue"]),
        capabilities: vec!["cloud-profile:x".to_string()],
        ..IssueInput::default()
    };
    let host = |host: &[&str], seats: &[&str]| HostInput {
        held_capabilities: host.iter().map(|s| (*s).to_string()).collect(),
        held_in_seats: vec![seats.iter().map(|s| (*s).to_string()).collect()],
        ..HostInput::default()
    };
    let one = |issue: IssueInput, host: HostInput| {
        let inputs = Inputs {
            issues: vec![issue],
            host,
            ..Inputs::default()
        };
        classify(&inputs).remove(0)
    };
    // Held by the host itself: an ordinary Builder step that carries the
    // requirement to the spawn.
    let item = one(marked.clone(), host(&["cloud-profile:x"], &[]));
    assert_eq!(item.verdict, Verdict::Step(Step::Builder));
    assert_eq!(item.state, ItemState::Ready);
    assert_eq!(item.lane, Lane::Normal);
    assert_eq!(item.required_capabilities, vec!["cloud-profile:x".to_string()]);
    // Held by a seat on the host only: still drawable; the walk lands it there.
    assert_eq!(
        one(marked.clone(), host(&[], &["cloud-profile:x"])).verdict,
        Verdict::Step(Step::Builder)
    );
    // Held nowhere on this host: a weight-0 pass, no label change, so the
    // item waits for a later tick or another host.
    let passed = one(marked.clone(), host(&["host-sudo"], &[]));
    assert_eq!(passed.verdict, Verdict::Pass(PassReason::CapabilityMissing));
    assert_eq!(passed.state, ItemState::Ready);
    assert!(passed.required_capabilities.is_empty());
    // Markers are ANDed: one held, one not, is not held.
    let both = IssueInput {
        capabilities: vec!["cloud-profile:x".to_string(), "tailnet-access".to_string()],
        ..marked.clone()
    };
    assert_eq!(
        one(both, host(&["cloud-profile:x"], &[])).verdict,
        Verdict::Pass(PassReason::CapabilityMissing)
    );
    // An unknown value fails closed on an unblocked item too.
    let typo = IssueInput {
        capabilities: vec!["cloud-profile:x".to_string()],
        unknown_capabilities: vec!["host-sud".to_string()],
        ..marked.clone()
    };
    assert_eq!(
        one(typo, host(&["cloud-profile:x", "host-sud"], &[])).verdict,
        Verdict::Pass(PassReason::CapabilityMissing)
    );
    // An unmarked item is routed as today, whatever the host holds.
    let plain = IssueInput {
        capabilities: Vec::new(),
        ..marked
    };
    let item = one(plain, host(&[], &[]));
    assert_eq!(item.verdict, Verdict::Step(Step::Builder));
    assert!(item.required_capabilities.is_empty());
}

/// The propose-only lane (#6893) is unchanged: only the host's own
/// environment admits a parked capability item, and its step carries the
/// requirement too, so the spawn keeps it off a seat that lacks it.
#[test]
fn a_parked_capability_item_still_needs_the_host_itself_to_hold_it() {
    let parked = IssueInput {
        number: 12,
        labels: labels(&["loom:issue", "loom:blocked"]),
        park: ParkKind::Capability,
        capabilities: vec!["host-sudo".to_string()],
        ..IssueInput::default()
    };
    let seats_only = HostInput {
        held_in_seats: vec![["host-sudo".to_string()].into()],
        ..HostInput::default()
    };
    let inputs = Inputs {
        issues: vec![parked.clone()],
        host: seats_only,
        ..Inputs::default()
    };
    assert_eq!(classify(&inputs)[0].verdict, Verdict::Pass(PassReason::CapabilityMissing));
    let inputs = Inputs {
        host: HostInput {
            held_capabilities: ["host-sudo"].iter().map(|s| (*s).to_string()).collect(),
            ..HostInput::default()
        },
        ..inputs
    };
    let item = &classify(&inputs)[0];
    assert_eq!(item.verdict, Verdict::Step(Step::Builder));
    assert_eq!(item.lane, Lane::Capability);
    assert_eq!(item.required_capabilities, vec!["host-sudo".to_string()]);
}

fn trusted(bodies: &[&str]) -> TrustedComments {
    TrustedComments(bodies.iter().map(|b| (*b).to_string()).collect(), Vec::new())
}

#[test]
fn pull_markers_come_from_trusted_comments() {
    assert_eq!(
        PullMarkers::from_trusted(&trusted(&[]), "o/r", 5),
        PullMarkers {
            orphan_stack_replaced: Some(false),
            ..PullMarkers::default()
        }
    );
    let hold = format!("{CRITICAL_FILE_HOLD_MARKER}\nheld");
    let marked = PullMarkers::from_trusted(&trusted(&[&hold]), "o/r", 5);
    assert!(marked.champion_hold && !marked.doctor_cycle_capped);
    let cap = format!("{DOCTOR_CYCLE_CAP_MARKER}\ncapped");
    let capped = PullMarkers::from_trusted(&trusted(&[&hold, &cap]), "o/r", 5);
    assert!(capped.champion_hold && capped.doctor_cycle_capped);
}

#[test]
fn pull_markers_record_the_hold_head_until_a_release() {
    let hold = format!("{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head=abc1234 -->");
    let m = PullMarkers::from_trusted(&trusted(&[&hold]), "o/r", 5);
    assert_eq!(m.hold_head.as_deref(), Some("abc1234"));
    let released =
        PullMarkers::from_trusted(&trusted(&[&hold, "clear the hold \u{2014} ok"]), "o/r", 5);
    assert_eq!(released.hold_head, None);
}

#[test]
fn trusted_comments_drop_untrusted_authors() {
    let policy = crate::comment_trust::TrustPolicy::new(
        crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
        None,
        Vec::new(),
    );
    let comments = vec![
        serde_json::json!({"body": "insider", "user": {"login": "a", "type": "User"}, "author_association": "MEMBER"}),
        serde_json::json!({"body": "outsider", "user": {"login": "b", "type": "User"}, "author_association": "NONE"}),
    ];
    assert_eq!(TrustedComments::filtered(&policy, comments).bodies(), ["insider".to_string()]);
}

#[test]
fn issue_markers_read_the_send_back_and_kept_landings() {
    let marker = revise_marker("Title", "Body\n");
    // The shell's `$(...)` strips trailing newlines before hashing.
    assert_eq!(marker, revise_marker("Title\n", "Body"));
    assert!(marker.starts_with("<!-- champion:revise:body-") && marker.len() == 26 + 16 + 4);
    let review = format!("Champion Review: NEEDS REVISION\n{marker}");
    let route = format!("{}\nback to Curator", super::super::landed_prefilter::route_marker(902));
    let m = IssueMarkers::from_trusted(&trusted(&[&review, &route]), "Title", "Body");
    assert!(m.send_back);
    assert_eq!(m.landed_kept, vec![902]);
    // A revision changes the body, so the send-back is answered.
    let revised = IssueMarkers::from_trusted(&trusted(&[&review]), "Title", "Body\n## Revision");
    assert!(!revised.send_back);
}

#[test]
fn retired_labels_fold_through_the_registry() {
    assert_eq!(
        canonical_labels(&labels(&["loom:operator-only", "loom:issue"])),
        labels(&["loom:issue", "loom:operator"])
    );
    // The revise label maps to triage and takes curated with it (#11860).
    assert_eq!(
        canonical_labels(&labels(&["loom:needs-revision", "loom:curated"])),
        labels(&["loom:triage"])
    );
    // A retired name with no replacement is dropped.
    assert_eq!(
        canonical_labels(&labels(&["loom:urgent", "loom:issue"])),
        labels(&["loom:issue"])
    );
}

/// #12957: an item carries its issue's story points; a PR item its closing
/// issue's; an unsized item, a stacked label or a PR that only links by
/// `Part of` carries none (absent, never 0). Points never change a verdict.
#[test]
fn items_carry_their_story_points_from_the_labels_in_hand() {
    let issue = |number: u32, l: &[&str]| IssueInput {
        number,
        labels: labels(l),
        ..IssueInput::default()
    };
    let pull = |number: u32, body: &str| PullInput {
        number,
        labels: labels(&["loom:review-requested"]),
        body: Some(body.into()),
        same_repo: true,
        ..PullInput::default()
    };
    let items = classify(&Inputs {
        issues: vec![
            issue(1, &["loom:issue", "points:5"]),
            issue(2, &["loom:issue"]),
            issue(3, &["loom:issue", "points:3", "points:8"]),
            issue(4, &["loom:building", "points:13"]),
            issue(5, &["loom:epic", "points:8"]),
        ],
        pulls: vec![pull(40, "Closes #4"), pull(50, "Part of #5")],
        ..Inputs::default()
    });
    let by_issue = |n: u32| items.iter().find(|i| i.issue == Some(n)).unwrap();
    assert_eq!(by_issue(1).step(), Some(Step::Builder));
    assert_eq!(by_issue(1).story_points, Some(5));
    assert_eq!(by_issue(2).story_points, None, "unsized is absent, not 0");
    assert_eq!(by_issue(3).story_points, None, "a stacked label is omitted");
    // A Judge step on PR 40 carries the points of #4, the issue it closes.
    let judge = by_issue(4);
    assert_eq!((judge.step(), judge.pr), (Some(Step::Judge), Some(40)));
    assert_eq!(judge.story_points, Some(13));
    // PR 50 joins the epic only through `Part of`: no closing issue, no size.
    let part_of = by_issue(5);
    assert_eq!(part_of.pr, Some(50));
    assert_eq!(part_of.story_points, None);

    // A PR-only item (a second PR closing an issue another PR joined) reads
    // the issue it closes too.
    let items = classify(&Inputs {
        issues: vec![issue(6, &["loom:building", "points:2"])],
        pulls: vec![pull(60, "Closes #6"), pull(61, "Closes #6")],
        ..Inputs::default()
    });
    let second = items.iter().find(|i| i.pr == Some(61)).unwrap();
    assert_eq!(second.issue, None);
    assert_eq!(second.story_points, Some(2));
}

/// #13244: a body-marked tracker passes `tracker` for every audited label
/// shape, and the same labels without the marker keep their normal step.
#[test]
fn a_tracker_marker_passes_whatever_the_labels() {
    let shapes: [&[&str]; 3] = [
        &["loom:issue", "loom:curated", "loom:blocked"],
        &["loom:issue"],
        &["loom:triage"],
    ];
    for l in shapes {
        let issue = |tracker: bool| IssueInput {
            number: 4,
            labels: labels(l),
            tracker,
            ..IssueInput::default()
        };
        let marked = classify(&Inputs {
            issues: vec![issue(true)],
            ..Inputs::default()
        });
        assert_eq!(marked[0].step(), None, "{l:?}");
        assert_eq!(marked[0].verdict, Verdict::Pass(PassReason::Tracker), "{l:?}");
        assert_eq!(PassReason::Tracker.as_str(), "tracker");
        // #17660: Champion's hold digest passes the same way, under its own name.
        let digest = classify(&Inputs {
            issues: vec![IssueInput {
                digest: true,
                ..issue(false)
            }],
            ..Inputs::default()
        });
        assert_eq!(digest[0].state, ItemState::Digest, "{l:?}");
        assert_eq!(digest[0].verdict, Verdict::Pass(PassReason::Digest), "{l:?}");
        assert_eq!(PassReason::Digest.as_str(), "digest");
        let plain = classify(&Inputs {
            issues: vec![issue(false)],
            ..Inputs::default()
        });
        assert_ne!(plain[0].verdict, Verdict::Pass(PassReason::Tracker), "{l:?}");
    }
    let plain_ready = classify(&Inputs {
        issues: vec![IssueInput {
            number: 5,
            labels: labels(&["loom:issue"]),
            ..IssueInput::default()
        }],
        ..Inputs::default()
    });
    assert_eq!(plain_ready[0].target(), Some(5));
}

/// #13367: an approved PR flagged `loom:merge-conflict` is a pass, not a
/// `champion_merge` step; the same PR without the flag is still merged.
#[test]
fn an_approved_conflicting_pr_is_not_a_merge_step() {
    let pr = |labels: &[&str]| Inputs {
        pulls: vec![PullInput {
            number: 70,
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            ..PullInput::default()
        }],
        ..Inputs::default()
    };
    let conflicting = classify(&pr(&["loom:pr", "loom:merge-conflict"]));
    assert_eq!(conflicting[0].step(), None);
    assert_eq!(conflicting[0].verdict, Verdict::Pass(PassReason::Conflicting));
    assert_eq!(PassReason::Conflicting.as_str(), "conflicting");
    let clean = classify(&pr(&["loom:pr"]));
    assert_eq!(clean[0].step(), Some(Step::ChampionMerge));
}

#[test]
fn guide_unparked_conflict_reaches_doctor_even_with_a_ci_failure_label() {
    let mut inputs = Inputs {
        pulls: vec![PullInput {
            number: 514,
            labels: labels(&[
                "loom:blocked",
                "loom:changes-requested",
                "loom:merge-conflict",
                "loom:ci-failure",
            ]),
            base_ref: Some("main".to_string()),
            ..PullInput::default()
        }],
        ..Inputs::default()
    };
    assert_eq!(classify(&inputs)[0].verdict, Verdict::Pass(PassReason::Blocked));
    inputs.pulls[0]
        .labels
        .retain(|label| label != "loom:blocked");
    assert_eq!(classify(&inputs)[0].step(), Some(Step::Doctor));
}

/// #13737: an approved, unheld PR on a Loom stack branch is a pass (the janitor
/// would only skip it); any other base, and any held/contradictory/conflicting
/// stacked PR, keeps its existing verdict.
#[test]
fn an_approved_stacked_pr_is_not_a_merge_step() {
    let pr = |labels: &[&str], base: Option<&str>| Inputs {
        pulls: vec![PullInput {
            number: 70,
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            base_ref: base.map(str::to_string),
            ..PullInput::default()
        }],
        ..Inputs::default()
    };
    for base in ["feature/issue-371", "feature/harness-ops-350"] {
        let stacked = classify(&pr(&["loom:pr"], Some(base)));
        assert_eq!(stacked[0].step(), None, "{base}");
        assert_eq!(stacked[0].verdict, Verdict::Pass(PassReason::Stacked));
    }
    assert_eq!(PassReason::Stacked.as_str(), "stacked");
    for base in [
        Some("main"),
        Some("release/x"),
        Some("feature/issue-371-x"),
        None,
    ] {
        let c = classify(&pr(&["loom:pr"], base));
        assert_eq!(c[0].step(), Some(Step::ChampionMerge), "{base:?}");
    }
    let conflicting = classify(&pr(&["loom:pr", "loom:merge-conflict"], Some("feature/issue-371")));
    assert_eq!(conflicting[0].verdict, Verdict::Pass(PassReason::Conflicting));
    let contradictory =
        classify(&pr(&["loom:pr", "loom:changes-requested"], Some("feature/issue-371")));
    assert_eq!(contradictory[0].step(), Some(Step::Doctor));
    let blocked = classify(&pr(&["loom:pr", "loom:blocked"], Some("feature/issue-371")));
    assert_eq!(blocked[0].verdict, Verdict::Pass(PassReason::Blocked));
}

/// #13891: a host's `extraSkipLabels` veto reaches every issue row and a PR's
/// linked issue; an empty list changes nothing.
#[test]
fn host_skip_label_passes_issue_triage_and_linked_pr() {
    let host = HostInput {
        extra_skip_labels: vec!["codex-pilot".into()],
        ..HostInput::default()
    };
    let issue = |n: u32, l: &[&str]| IssueInput {
        number: n,
        labels: labels(l),
        ..IssueInput::default()
    };
    let inputs = |host: &HostInput| Inputs {
        issues: vec![
            issue(1, &["loom:issue", "codex-pilot"]),
            issue(2, &["loom:triage", "codex-pilot"]),
            issue(3, &["loom:issue", "codex-pilot"]),
        ],
        pulls: vec![PullInput {
            number: 70,
            labels: labels(&["loom:review-requested"]),
            body: Some("Closes #3".into()),
            same_repo: true,
            ..PullInput::default()
        }],
        host: host.clone(),
        ..Inputs::default()
    };
    for item in classify(&inputs(&host)) {
        assert_eq!(item.verdict, Verdict::Pass(PassReason::HostSkipLabel), "{item:?}");
    }
    let open = classify(&inputs(&HostInput::default()));
    assert!(open.iter().all(|i| i.step().is_some()), "{open:?}");
    assert_eq!(PassReason::HostSkipLabel.as_str(), "host_skip_label");
}

/// A held issue named without a closing phrase waits for the PR's branch
/// metadata. Whichever way it resolves, a review is drawn (#18005): a join
/// is no refusal of one, and a verified mention binds nothing. A merge fails
/// closed on the unverified link, naming the held issue either way.
#[test]
fn held_non_closing_link_waits_for_branch_metadata() {
    let mut inputs = Inputs {
        issues: vec![IssueInput {
            number: 9,
            labels: labels(&["loom:operator"]),
            ..IssueInput::default()
        }],
        pulls: vec![PullInput {
            number: 90,
            labels: labels(&["loom:pr"]),
            body: Some("Part of #9".into()),
            linkage_unverified: true,
            ..PullInput::default()
        }],
        ..Inputs::default()
    };
    let held = classify(&inputs).remove(0);
    assert_eq!(held.verdict, Verdict::Pass(PassReason::OperatorLinkUnverified));
    assert_eq!(held.operator_hold_issue, Some(9));
    // No hidden link can refuse a review under an operator hold.
    inputs.pulls[0].labels = labels(&["loom:review-requested"]);
    inputs.pulls[0].head_repo_unknown = true;
    let blind = classify(&inputs).remove(0);
    assert_eq!(blind.step(), Some(Step::Judge));
    inputs.pulls[0].head_repo_unknown = false;
    inputs.pulls[0].head_ref = Some("topic".into());
    let review = classify(&inputs).remove(0);
    assert_eq!(review.step(), Some(Step::Judge));
    assert_eq!(review.operator_hold_issue, None);
    inputs.pulls[0].labels = labels(&["loom:pr"]);
    inputs.pulls[0].head_ref = Some("feature/issue-9".into());
    inputs.pulls[0].same_repo = true;
    inputs.pulls[0].linkage_unverified = false;
    let held = classify(&inputs).remove(0);
    assert_eq!(held.verdict, Verdict::Pass(PassReason::Operator));
    assert_eq!(held.operator_hold_issue, Some(9));
    inputs.pulls[0].head_ref = Some("topic".into());
    let mention = classify(&inputs).remove(0);
    assert_eq!(mention.step(), Some(Step::ChampionMerge));
    assert_eq!(mention.operator_hold_issue, None);
}

/// #18005: an operator hold on the issue a PR closes or builds, by closing
/// phrase or by Builder branch, draws the PR's Judge and Doctor steps and
/// passes every other one, so nothing that can merge is offered. A verified
/// `Part of` mention on another branch binds nothing (#14808): every stage
/// classifies as it does with no hold anywhere, merge included.
#[test]
fn a_linked_operator_hold_draws_reviews_and_passes_every_other_step() {
    const ISSUE: u32 = 30;
    let held = PullMarkers::from_trusted(&trusted(&[MERGE_RISK_HOLD_MARKER]), "o/r", 300);
    let stages: [(Vec<String>, PullMarkers, Option<Step>); 5] = [
        (labels(&["loom:review-requested"]), PullMarkers::default(), Some(Step::Judge)),
        (labels(&["loom:changes-requested"]), PullMarkers::default(), Some(Step::Doctor)),
        (labels(&["loom:pr"]), PullMarkers::default(), None),
        // Champion triage of an unlabelled PR.
        (Vec::new(), PullMarkers::default(), None),
        // Champion hold re-evaluation of a held approval.
        (labels(&[APPROVED, "loom:blocked"]), held, None),
    ];
    let inputs = |body: &str,
                  head: Option<&str>,
                  pr_labels: &[String],
                  markers: &PullMarkers,
                  operator: bool| {
        let mut issue = labels(&["loom:building"]);
        if operator {
            issue.push("loom:operator".into());
        }
        Inputs {
            issues: vec![IssueInput {
                number: ISSUE,
                labels: issue,
                ..IssueInput::default()
            }],
            pulls: vec![PullInput {
                number: 300,
                labels: pr_labels.to_vec(),
                body: Some(body.into()),
                head_ref: head.map(str::to_string),
                same_repo: true,
                markers: markers.clone(),
                ..PullInput::default()
            }],
            ..Inputs::default()
        }
    };
    for (body, head, binds) in [
        ("Closes #30", "topic", true),
        ("Part of #30", "feature/issue-30", true),
        ("Part of #30", "topic", false),
    ] {
        for (pr_labels, markers, review) in &stages {
            let label = format!("{body:?} on {head:?} with {pr_labels:?}");
            let free = classify(&inputs(body, Some(head), pr_labels, markers, false)).remove(0);
            let item = classify(&inputs(body, Some(head), pr_labels, markers, true)).remove(0);
            assert_eq!((item.issue, item.pr), (Some(ISSUE), Some(300)), "{label}");
            match review {
                Some(step) => assert_eq!(free.step(), Some(*step), "unheld: {label}"),
                None => assert!(
                    matches!(
                        free.step(),
                        Some(
                            Step::ChampionMerge
                                | Step::ChampionTriage
                                | Step::ChampionHoldReevaluate
                        )
                    ),
                    "unheld: {label}"
                ),
            }
            if binds {
                if let Some(step) = review {
                    assert_eq!(item.step(), Some(*step), "held: {label}");
                    assert_eq!(item.operator_hold_issue, None, "{label}");
                } else {
                    assert_eq!(item.state, ItemState::Operator, "{label}");
                    assert_eq!(item.verdict, Verdict::Pass(PassReason::Operator), "{label}");
                    assert_eq!(item.operator_hold_issue, Some(ISSUE), "{label}");
                }
            } else {
                assert_eq!((item.state, item.verdict), (free.state, free.verdict), "{label}");
                assert_eq!(item.operator_hold_issue, None, "{label}");
            }
        }
    }
    // The held issue itself gets no Builder, and a second PR built on its
    // branch is its own item under the same rule.
    let alone = classify(&Inputs {
        issues: vec![IssueInput {
            number: ISSUE,
            labels: labels(&["loom:issue", "loom:operator"]),
            ..IssueInput::default()
        }],
        ..Inputs::default()
    })
    .remove(0);
    assert_eq!(alone.verdict, Verdict::Pass(PassReason::Operator));
    let mut second = inputs(
        "Closes #30",
        Some("topic"),
        &labels(&["loom:pr"]),
        &PullMarkers::default(),
        true,
    );
    second.pulls.push(PullInput {
        number: 301,
        labels: labels(&["loom:review-requested"]),
        head_ref: Some("feature/issue-30".into()),
        same_repo: true,
        ..PullInput::default()
    });
    let items = classify(&second);
    let owner = items.iter().find(|item| item.pr == Some(300)).unwrap();
    assert_eq!(
        (owner.verdict, owner.operator_hold_issue),
        (Verdict::Pass(PassReason::Operator), Some(ISSUE))
    );
    let other = items.iter().find(|item| item.pr == Some(301)).unwrap();
    assert_eq!((other.issue, other.step()), (None, Some(Step::Judge)));
}

/// #18005: the gates around a linked hold still pass the review it would
/// admit, and a hold on the PR itself stays the PR's own.
#[test]
fn the_gates_around_a_linked_hold_still_pass_the_review_it_admits() {
    let inputs = |pr: &[&str], issue: &[&str], second: Option<(&str, &[&str])>| {
        let mut issues = vec![IssueInput {
            number: 40,
            labels: labels(issue),
            ..IssueInput::default()
        }];
        let mut body = "Closes #40".to_string();
        if let Some((kind, labels_of)) = second {
            issues.push(IssueInput {
                number: 41,
                labels: labels(labels_of),
                ..IssueInput::default()
            });
            body = format!("{body}\n{kind} #41");
        }
        Inputs {
            issues,
            pulls: vec![PullInput {
                number: 400,
                labels: labels(pr),
                body: Some(body),
                head_ref: Some("topic".into()),
                same_repo: true,
                ..PullInput::default()
            }],
            host: HostInput {
                extra_skip_labels: vec!["codex-pilot".into()],
                ..HostInput::default()
            },
            ..Inputs::default()
        }
    };
    let review = &["loom:review-requested"][..];
    let held = &["loom:building", "loom:operator"][..];
    let own = classify(&inputs(&["loom:review-requested", "loom:operator"], held, None)).remove(0);
    assert_eq!(own.verdict, Verdict::Pass(PassReason::Operator));
    assert_eq!(own.operator_hold_issue, None);
    assert_eq!(
        classify(&inputs(review, held, Some(("Part of", &["loom:frozen"][..]))))
            .remove(0)
            .verdict,
        Verdict::Pass(PassReason::Frozen)
    );
    assert_eq!(
        classify(&inputs(&["loom:review-requested", "external"], held, None))
            .remove(0)
            .verdict,
        Verdict::Pass(PassReason::HardExclusion)
    );
    assert_eq!(
        classify(&inputs(review, &["loom:building", "loom:operator", "codex-pilot"], None))
            .remove(0)
            .verdict,
        Verdict::Pass(PassReason::HostSkipLabel)
    );
    assert_eq!(
        classify(&inputs(&["loom:review-requested", "loom:reviewing"], held, None))
            .remove(0)
            .verdict,
        Verdict::Pass(PassReason::Claimed)
    );
    // An unheld issue's `loom:building` is no claim on an item with an open PR.
    assert_eq!(
        classify(&inputs(review, &["loom:building"], None))
            .remove(0)
            .step(),
        Some(Step::Judge)
    );
    assert_eq!(classify(&inputs(review, held, None)).remove(0).step(), Some(Step::Judge));
}

/// #18005: the protected second Judge is a review as well, so a linked hold
/// does not pass it. The Champion re-evaluation its verdict would release,
/// and the merge after it, stay passed.
#[test]
fn a_linked_hold_leaves_the_second_judge_and_passes_the_re_evaluation() {
    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    let bot = |id: u64, body: String| {
        serde_json::json!({
            "id": id,
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": body,
        })
    };
    let lease = |id: u64, s: &str, r: &str| {
        bot(
            id,
            format!("<!-- loom:pr-lease-released role=judge host=h sweep={s} step=judge runtime={r} -->"),
        )
    };
    let approval = |id: u64, s: &str, r: &str| {
        bot(
            id,
            format!(
                "ok\n<!-- loom:verdict-runtime runtime={r} session={s} -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"
            ),
        )
    };
    let hold = bot(
        30,
        format!("{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->"),
    );
    let markers = |records: Vec<serde_json::Value>| {
        let bodies = records
            .iter()
            .filter_map(|r| r["body"].as_str().map(str::to_string))
            .collect();
        PullMarkers::from_trusted(&TrustedComments(bodies, records), "o/r", 20)
    };
    let inputs = |m: PullMarkers| Inputs {
        issues: vec![IssueInput {
            number: 21,
            labels: labels(&["loom:building", "loom:operator"]),
            ..IssueInput::default()
        }],
        pulls: vec![PullInput {
            number: 20,
            labels: labels(&[APPROVED, "loom:blocked"]),
            body: Some("Closes #21".into()),
            head_ref: Some("topic".into()),
            same_repo: true,
            markers: m,
            ..PullInput::default()
        }],
        ..Inputs::default()
    };
    let one = markers(vec![
        lease(1, "step-judge-20-1", "claude"),
        approval(10, "step-judge-20-1", "claude"),
        hold.clone(),
    ]);
    let item = classify(&inputs(one)).remove(0);
    assert_eq!(item.state, ItemState::Held);
    assert_eq!(item.step(), Some(Step::Judge));
    assert_eq!(item.target(), Some(20));
    assert_eq!(item.second_review.map(|s| s.exclude_runtimes), Some(vec!["claude".to_string()]));
    let two = markers(vec![
        lease(1, "step-judge-20-1", "claude"),
        lease(2, "step-judge-20-2", "codex"),
        approval(10, "step-judge-20-1", "claude"),
        hold,
        approval(40, "step-judge-20-2", "codex"),
    ]);
    let passed = classify(&inputs(two)).remove(0);
    assert_eq!(passed.verdict, Verdict::Pass(PassReason::Operator));
    assert_eq!(passed.operator_hold_issue, Some(21));
}

/// #16709: a held, approved PR one runtime short of its two-runtime proof is
/// a Judge step carrying the runtimes to avoid, not a Champion re-evaluation;
/// a complete proof (or none asked for) keeps the Champion row.
#[test]
fn a_held_pr_short_one_runtime_draws_the_second_judge() {
    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    let lease = |id: u64, s: &str, r: &str| {
        serde_json::json!({
            "id": id,
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": format!("<!-- loom:pr-lease-released role=judge host=h sweep={s} step=judge runtime={r} -->"),
        })
    };
    let approval = |id: u64, s: &str, r: &str| {
        serde_json::json!({
            "id": id,
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": format!(
                "ok\n<!-- loom:verdict-runtime runtime={r} session={s} -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"
            ),
        })
    };
    let hold = serde_json::json!({"id": 30, "body": format!("{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->")});
    let markers = |records: Vec<serde_json::Value>| {
        let bodies = records
            .iter()
            .filter_map(|r| r["body"].as_str().map(str::to_string))
            .collect();
        PullMarkers::from_trusted(&TrustedComments(bodies, records), "o/r", 5)
    };
    let item_for = |m: PullMarkers| {
        let inputs = Inputs {
            pulls: vec![PullInput {
                number: 20,
                labels: labels(&[APPROVED, "loom:blocked"]),
                markers: m,
                ..PullInput::default()
            }],
            ..Inputs::default()
        };
        classify(&inputs).remove(0)
    };
    let one = markers(vec![
        lease(1, "step-judge-20-1", "claude"),
        approval(10, "step-judge-20-1", "claude"),
        hold.clone(),
    ]);
    assert!(one.champion_hold);
    let item = item_for(one);
    assert_eq!(item.step(), Some(Step::Judge));
    assert_eq!(item.target(), Some(20));
    let review = item
        .second_review
        .expect("the runtimes to avoid ride on the item");
    assert_eq!(
        (review.head.as_str(), review.exclude_runtimes),
        (HEAD, vec!["claude".to_string()])
    );

    let two = markers(vec![
        lease(1, "step-judge-20-1", "claude"),
        lease(2, "step-judge-20-2", "codex"),
        approval(10, "step-judge-20-1", "claude"),
        hold.clone(),
        approval(40, "step-judge-20-2", "codex"),
    ]);
    let item = item_for(two);
    assert_eq!(item.step(), Some(Step::ChampionHoldReevaluate));
    assert_eq!(item.second_review, None);

    // Two approvals already present before the hold still redraw Champion as CI/watch change.
    let marked = markers(vec![
        lease(1, "step-judge-20-1", "claude"),
        lease(2, "step-judge-20-2", "codex"),
        approval(10, "step-judge-20-1", "claude"),
        approval(20, "step-judge-20-2", "codex"),
        hold.clone(),
    ]);
    assert!(marked.retry_protected);
    assert_eq!(item_for(marked).step(), Some(Step::ChampionHoldReevaluate));
    let legacy = approval(10, "step-judge-20-1", "claude");
    let request = item_for(markers(vec![legacy.clone(), hold.clone()]));
    assert_eq!(request.step(), Some(Step::Judge));
    assert!(request.second_review.unwrap().exclude_runtimes.is_empty());
    let independent = serde_json::json!({"id": 35, "body": format!(
        "<!-- champion:protected-assessment kind=merge-risk -->\n<!-- champion:protected-merge state=independent head={HEAD} -->")});
    let marked = markers(vec![legacy, hold, independent]);
    assert!(!marked.retry_protected);
    assert!(marked.second_review.is_none());
}

#[test]
fn a_recheck_at_a_newer_head_draws_the_second_judge_there() {
    const OLD: &str = "ed058db8c0000000000000000000000000000000";
    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    let lease = |id: u64, s: &str, r: &str| {
        serde_json::json!({
            "id": id,
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": format!("<!-- loom:pr-lease-released role=judge host=h sweep={s} step=judge runtime={r} -->"),
        })
    };
    let approval = |id: u64, s: &str, r: &str| {
        serde_json::json!({
            "id": id,
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": format!(
                "ok\n<!-- loom:verdict-runtime runtime={r} session={s} -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"
            ),
        })
    };
    let notice = |protected: bool| {
        serde_json::json!({"id": 30, "body": format!(
            "{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={OLD} -->{}",
            if protected {
                format!("\n<!-- champion:protected-merge state=waiting head={OLD} -->")
            } else {
                String::new()
            }
        )})
    };
    let recheck = serde_json::json!({"id": 40, "body": format!(
        "<!-- champion:protected-assessment kind=merge-risk -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->")});
    let item_for = |records: Vec<serde_json::Value>| {
        let bodies = records
            .iter()
            .filter_map(|r| r["body"].as_str().map(str::to_string))
            .collect();
        let markers = PullMarkers::from_trusted(&TrustedComments(bodies, records), "o/r", 5);
        let inputs = Inputs {
            pulls: vec![PullInput {
                number: 20,
                labels: labels(&[APPROVED, "loom:blocked"]),
                markers,
                ..PullInput::default()
            }],
            ..Inputs::default()
        };
        classify(&inputs).remove(0)
    };
    let first = vec![
        lease(1, "step-judge-20-1", "claude"),
        approval(10, "step-judge-20-1", "claude"),
    ];
    for notice in [notice(true), notice(false)] {
        let mut records = first.clone();
        records.push(notice);
        records.push(recheck.clone());
        let item = item_for(records);
        assert_eq!(item.step(), Some(Step::Judge));
        let review = item
            .second_review
            .expect("the recheck's head rides on the item");
        assert_eq!(
            (review.head.as_str(), review.exclude_runtimes),
            (HEAD, vec!["claude".to_string()])
        );
    }
}

#[test]
fn stacked_orphan_flags_do_not_dispatch_doctor_without_queue_labels() {
    let head = "d".repeat(40);
    let flag = crate::claim_reconciliation::orphan_stack::flagged_marker(17304, &head);
    let cap = crate::champion_hold::DOCTOR_CYCLE_CAP_MARKER.to_string();

    let classify_pr = |ls: &[&str], base: &str, comments: &[&str]| {
        classify(&Inputs {
            pulls: vec![PullInput {
                number: 17308,
                labels: labels(ls),
                base_ref: Some(base.to_string()),
                markers: PullMarkers::from_trusted(&trusted(comments), "o/r", 17308),
                ..PullInput::default()
            }],
            ..Inputs::default()
        })
        .remove(0)
        .verdict
    };

    // The flag alone does not distinguish a current orphan from a child
    // moved onto a live stack. Reconciliation owns the label transition.
    let base = "feature/issue-17287";
    assert_eq!(classify_pr(&[APPROVED], base, &[&flag]), Verdict::Pass(PassReason::Stacked));
    assert_eq!(
        classify_pr(&[APPROVED, MERGE_CONFLICT], base, &[&flag]),
        Verdict::Pass(PassReason::Conflicting)
    );

    let routed = [CHANGES_REQUESTED, MERGE_CONFLICT];
    assert_eq!(classify_pr(&routed, base, &[&flag]), Verdict::Step(Step::Doctor));
    let replaced = crate::orphan_replace::replaced_marker(17500);
    for stopped in [&replaced, &cap] {
        assert_eq!(
            classify_pr(&routed, base, &[&flag, stopped]),
            Verdict::Pass(PassReason::Stacked)
        );
    }
    assert_eq!(
        classify_pr(&[CHANGES_REQUESTED, MERGE_CONFLICT, "loom:blocked"], base, &[&flag]),
        Verdict::Pass(PassReason::Blocked)
    );
}

#[test]
fn a_doctor_cycle_capped_held_pr_skips_the_second_review_judge() {
    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    let record = |id: u64, body: String| {
        serde_json::json!({
            "id": id,
            "created_at": format!("2026-12-06T00:00:{id:02}Z"),
            "html_url": format!("https://example.org/o/r/pull/20#issuecomment-{id}"),
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": body,
        })
    };
    let records = vec![
        record(
            1,
            "<!-- loom:pr-lease-released role=judge host=h sweep=step-judge-20-1 step=judge runtime=claude -->".into(),
        ),
        record(
            10,
            format!(
                "ok\n<!-- loom:verdict-runtime runtime=claude session=step-judge-20-1 -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"
            ),
        ),
        record(
            20,
            format!(
                "{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->"
            ),
        ),
        record(30, format!("{DOCTOR_CYCLE_CAP_MARKER}\ncapped")),
    ];
    let bodies = records
        .iter()
        .filter_map(|r| r["body"].as_str().map(str::to_string))
        .collect();
    let capped = PullMarkers::from_trusted(&TrustedComments(bodies, records), "o/r", 20);
    assert!(capped.champion_hold && capped.doctor_cycle_capped);
    assert!(!capped.retry_protected);
    assert_eq!(capped.second_review, None);

    let classify_pr = |markers: PullMarkers| {
        classify(&Inputs {
            pulls: vec![PullInput {
                number: 20,
                labels: labels(&[APPROVED, "loom:blocked"]),
                markers,
                ..PullInput::default()
            }],
            ..Inputs::default()
        })
        .remove(0)
    };
    let item = classify_pr(capped);
    assert_ne!(item.step(), Some(Step::Judge));
    assert_eq!(item.step(), Some(Step::ChampionHoldReevaluate));
    assert_eq!(item.second_review, None);

    let direct = classify_pr(PullMarkers {
        champion_hold: true,
        doctor_cycle_capped: true,
        second_review: Some(SecondReview {
            head: HEAD.into(),
            exclude_runtimes: vec!["claude".into()],
        }),
        ..PullMarkers::default()
    });
    assert_ne!(direct.step(), Some(Step::Judge));
    assert_eq!(direct.step(), Some(Step::ChampionHoldReevaluate));
    assert_eq!(direct.second_review, None);
}

#[test]
fn a_human_superseded_park_on_a_held_pr_skips_the_second_review_judge() {
    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    let rec = |by: &str, at: &str, reason: &str| {
        crate::park_record::render_park(&[], Some(by), Some(at), Some(reason))
    };
    let champion = rec(
        crate::champion_hold::HOLD_BY,
        "2026-12-01T00:00:00Z",
        crate::champion_hold::MERGE_RISK_HOLD_REASON,
    );
    let human = rec("human", "2026-12-06T00:00:00Z", "operator hold");
    let markers = || PullMarkers {
        champion_hold: true,
        retry_protected: true,
        second_review: Some(SecondReview {
            head: HEAD.into(),
            exclude_runtimes: vec!["claude".into()],
        }),
        ..PullMarkers::default()
    };
    let run = |body: Option<String>| {
        classify(&Inputs {
            pulls: vec![PullInput {
                number: 24,
                labels: labels(&[APPROVED, "loom:blocked"]),
                body,
                markers: markers(),
                ..PullInput::default()
            }],
            ..Inputs::default()
        })
        .remove(0)
    };

    let held = run(Some(format!("PR body\n\n{champion}\n")));
    assert_eq!(held.step(), Some(Step::Judge));
    assert!(held.second_review.is_some());

    let parked = run(Some(format!("PR body\n\n{champion}\n\n{human}\n")));
    assert_eq!(
        (parked.state, parked.verdict),
        (ItemState::Blocked, Verdict::Pass(PassReason::Blocked))
    );
    assert_eq!(parked.second_review, None);
}

#[test]
fn a_rearmed_critical_file_hold_leaves_the_released_human_park_on_the_old_head() {
    use crate::champion_hold::{CRITICAL_FILE_HOLD_REASON, CRITICAL_FILE_RELEASED_MARKER};
    use crate::park_record::apply::compose_body;
    use serde_json::json;

    let old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let at = |minute: u8| format!("2026-12-06T00:{minute:02}:00Z");
    let notice = |sha: &str| {
        format!(
        "{CRITICAL_FILE_HOLD_MARKER}\n<!-- champion:hold-state head={sha} -->\n<!-- champion:protected-merge state=waiting head={sha} -->"
    )
    };
    let record = |minute: u8, body: String| {
        json!({
            "id": minute, "created_at": at(minute), "body": body,
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
        })
    };
    let park = |body: &str, who, minute, reason| {
        compose_body(body, &[], Some(who), &at(minute), Some(reason))
            .unwrap_or_else(|| body.to_string())
    };
    let initial = park("PR body", "champion", 1, CRITICAL_FILE_HOLD_REASON);
    let parked = park(&initial, "human", 2, "operator hold");
    // Re-applying the same Champion reason can leave the original body intact.
    let rearmed = park(&parked, "champion", 6, CRITICAL_FILE_HOLD_REASON);
    let records = vec![
        record(1, notice(old)),
        record(3, format!("{CRITICAL_FILE_RELEASED_MARKER}\n<!-- champion:hold-state head={old} -->")),
        record(4, "<!-- loom:pr-lease-released role=judge host=h sweep=step-judge-24-1 step=judge runtime=claude -->".into()),
        record(5, format!("<!-- loom:verdict-runtime runtime=claude session=step-judge-24-1 -->\n<!-- loom:verdict-sha sha={head} verdict=approved -->")),
        record(6, notice(head)),
    ];
    let policy = crate::comment_trust::TrustPolicy::new(
        crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
        None,
        Vec::new(),
    );
    let classify_at_head = |records: Vec<serde_json::Value>, body: &str| {
        let trusted = TrustedComments::filtered(&policy, records);
        let markers = PullMarkers::from_trusted(&trusted, "o/r", 24);
        classify(&Inputs {
            pulls: vec![PullInput {
                number: 24,
                labels: labels(&[APPROVED, "loom:blocked"]),
                body: Some(body.to_string()),
                markers,
                ..PullInput::default()
            }],
            ..Inputs::default()
        })
        .remove(0)
    };

    let released = classify_at_head(records.clone(), &rearmed);
    assert_eq!(released.step(), Some(Step::Judge));
    let review = released.second_review.unwrap();
    assert_eq!(review.head, head);
    assert_eq!(review.exclude_runtimes, ["claude"]);

    let mut awaiting_champion = records.clone();
    awaiting_champion.push(record(7, "<!-- loom:pr-lease-released role=judge host=h sweep=step-judge-24-2 step=judge runtime=codex -->".into()));
    awaiting_champion.push(record(8, format!("<!-- loom:verdict-runtime runtime=codex session=step-judge-24-2 -->\n<!-- loom:verdict-sha sha={head} verdict=approved -->")));
    assert_eq!(
        classify_at_head(awaiting_champion, &rearmed).step(),
        Some(Step::ChampionHoldReevaluate)
    );

    // A fresh notice at another head and an outsider's release cannot lift a person's park.
    let mut unreleased = records.clone();
    unreleased[1]["user"] = json!({"login": "outsider", "type": "User"});
    assert_eq!(
        classify_at_head(unreleased, &parked).verdict,
        Verdict::Pass(PassReason::Blocked)
    );

    let current = park(&rearmed, "human", 7, "waiting on operator sign-off");
    assert_eq!(classify_at_head(records, &current).verdict, Verdict::Pass(PassReason::Blocked));
}

#[test]
fn ratification_keys_do_not_intercept_a_second_review_for_a_merge_risk_hold() {
    use crate::champion_hold::ratification::{review_stamp, trusted_key_status, HOLD_MARKER};

    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    let record = |id: u64, body: String| {
        serde_json::json!({
            "id": id,
            "created_at": format!("2026-12-06T00:00:{id:02}Z"),
            "html_url": format!("https://example.org/o/r/pull/20#issuecomment-{id}"),
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": body,
        })
    };
    let lease = record(
        1,
        "<!-- loom:pr-lease-released role=judge host=h sweep=step-judge-20-1 step=judge runtime=claude -->".into(),
    );
    let approval = record(
        10,
        format!(
            "ok\n<!-- loom:verdict-runtime runtime=claude session=step-judge-20-1 -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"
        ),
    );
    let waiting_mr = record(
        20,
        format!(
            "{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->"
        ),
    );
    let key = |id: u64, k: &str, verdict: &str, block: &str| {
        record(
            id,
            format!(
                "<!-- RATIFY-KEY: {k} verdict={verdict} block={block} sha={HEAD} reviewer=ratification-{k} date=2026-12-06T00:00:{id:02}Z -->"
            ),
        )
    };
    let markers = |records: Vec<serde_json::Value>| {
        let bodies = records
            .iter()
            .filter_map(|r| r["body"].as_str().map(str::to_string))
            .collect();
        PullMarkers::from_trusted(&TrustedComments(bodies, records), "o/r", 20)
    };
    let eval = |markers: PullMarkers| {
        classify(&Inputs {
            pulls: vec![PullInput {
                number: 20,
                labels: labels(&[APPROVED, "loom:blocked"]),
                markers,
                ..PullInput::default()
            }],
            ..Inputs::default()
        })
        .remove(0)
    };

    let protected = vec![lease, approval, waiting_mr];
    for (k, verdict, block) in [
        ("ee", "request-changes", "o/r#20"),
        ("ee", "request-changes", "o/r#99"),
        ("market", "escalate", "o/r#20"),
        ("market", "uncompetitive", "o/r#20"),
    ] {
        let mut records = protected.clone();
        records.push(key(30, k, verdict, block));
        let marked = markers(records);
        assert!(marked.retry_protected);
        let item = eval(marked);
        assert_eq!(item.step(), Some(Step::Judge), "{k}={verdict} {block}");
        assert!(item.second_review.is_some());
    }

    let notice = |id, records: &[serde_json::Value]| {
        let status = trusted_key_status("o/r", 20, HEAD, records).unwrap();
        let stamp = review_stamp(Some(&status));
        record(
            id,
            format!("{HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:ratification-reviews {stamp} -->"),
        )
    };
    let mut held = protected;
    held.push(notice(25, &held));

    let mut other_pr = held.clone();
    other_pr.push(key(30, "ee", "request-changes", "o/r#99"));
    assert_eq!(markers(other_pr).hold_head.as_deref(), Some(HEAD));

    // The active ratification hold takes precedence and a late EE key wakes
    // Champion, which owns the author/session checks and the Doctor handoff.
    held.push(key(30, "ee", "request-changes", "o/r#20"));
    let pending = markers(held.clone());
    assert!(!pending.retry_protected);
    assert_eq!(pending.hold_head.as_deref(), Some(HEAD));
    assert!(pending.newer_hold_input);
    let item = eval(pending);
    assert_eq!(item.step(), Some(Step::ChampionHoldReevaluate));
    assert_eq!(item.second_review, None);

    // If the key is gated, Champion records the reviews in a refreshed
    // notice. The scheduler can then leave the hold quiet at the same head.
    held.push(notice(35, &held));
    let refreshed = markers(held);
    assert!(!refreshed.retry_protected);
    assert_eq!(refreshed.hold_head.as_deref(), Some(HEAD));
}

// ---- #17447: the operator's one-cycle Doctor grant -------------------------

mod cycle_grant {
    use super::*;
    use crate::champion_hold::doctor_grant::{Grant, CONSUMED_PREFIX};
    use crate::champion_hold::ratification::{HOLD_MARKER, RELEASED_MARKER};
    use crate::champion_hold::CAPPED_HOLD_RECOMMENDATION_MARKER;
    use crate::comment_trust::TrustPolicy;
    use serde_json::{json, Value};

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const OPERATOR: &str = "loom:operator";

    fn policy() -> TrustPolicy {
        TrustPolicy::new(
            crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
            Some("loom-self[bot]".to_string()),
            Vec::new(),
        )
    }

    fn comment(id: u64, body: String, login: &str, kind: &str, assoc: &str) -> Value {
        json!({"id": id, "body": body, "user": {"login": login, "type": kind},
               "author_association": assoc})
    }

    fn operator(id: u64, body: String) -> Value {
        comment(id, body, "rjwalters", "User", "OWNER")
    }

    fn bot(id: u64, body: String) -> Value {
        comment(id, body, "loom-fleet-dispatch[bot]", "Bot", "NONE")
    }

    fn grant(head: &str, scope: &str) -> String {
        format!("<!-- loom:doctor-cycle-grant head={head} -->\n{scope}")
    }

    fn key(verdict: &str, head: usize) -> String {
        format!(
            "<!-- RATIFY-KEY: ee verdict={verdict} block=o/r#21 sha={head:040x} \
             reviewer=ratification-ee date=2026-12-06T00:00:00Z -->"
        )
    }

    /// The Doctor-cycle cap: a hold notice, then the cap record.
    fn cycle_cap_thread() -> Vec<Value> {
        vec![
            bot(1, format!("{MERGE_RISK_HOLD_MARKER}\nheld")),
            bot(2, format!("{DOCTOR_CYCLE_CAP_MARKER}\nPR parked")),
        ]
    }

    /// The thrash bound: five reviewed heads, each blocked by the ee key.
    fn thrash_thread() -> Vec<Value> {
        let mut thread = vec![bot(1, format!("{MERGE_RISK_HOLD_MARKER}\nheld"))];
        for head in 0..5 {
            thread.push(bot(2 + head as u64, key("request-changes", head)));
        }
        thread
    }

    fn markers(thread: &[Value]) -> PullMarkers {
        let policy = policy();
        let trusted = TrustedComments::filtered(&policy, thread.to_vec());
        PullMarkers::from_trusted_bounded(&trusted, "o/r", 21, 5)
            .with_cycle_grant(&trusted, &policy, "o/r#21")
    }

    fn item(ls: &[&str], markers: PullMarkers, body: Option<&str>) -> Item {
        classify(&Inputs {
            pulls: vec![PullInput {
                number: 21,
                labels: labels(ls),
                body: body.map(str::to_string),
                markers,
                ..PullInput::default()
            }],
            ..Inputs::default()
        })
        .remove(0)
    }

    fn capped(thread: &[Value]) -> PullMarkers {
        let m = markers(thread);
        assert!(m.champion_hold && m.doctor_cycle_capped && m.cycle_grant.is_none());
        m
    }

    #[test]
    fn for_each_cap_a_current_operator_grant_admits_one_doctor_step() {
        let shape = [CHANGES_REQUESTED, "loom:blocked"];
        for (name, thread) in [
            ("cycle cap", cycle_cap_thread()),
            ("thrash", thrash_thread()),
        ] {
            let mut granted = thread.clone();
            granted.push(operator(30, grant(H1, "the bias relay only")));
            let m = markers(&granted);
            let want = Grant {
                head: H1.into(),
                scope: "the bias relay only".into(),
                id: 30,
                by: "rjwalters".into(),
                at: thread.len(),
            };
            assert_eq!(m.cycle_grant, Some(want.clone()), "{name}: the grant stands");
            let mut bound = m.clone();
            bound.bind_cycle_grant(Some(H1));
            let it = item(&shape, bound, None);
            assert_eq!(it.verdict, Verdict::Step(Step::Doctor), "{name}: Doctor under the grant");
            assert_eq!(it.cycle_grant, Some(want), "{name}: the step carries the grant");
            assert_eq!(it.state, ItemState::Held);

            // Without the grant, and with a stale one, the cap holds.
            assert_eq!(
                item(&shape, capped(&thread), None).verdict,
                Verdict::Pass(PassReason::Blocked)
            );
            for head in [Some(H2), None] {
                let mut stale = m.clone();
                stale.bind_cycle_grant(head);
                assert!(stale.cycle_grant.is_none(), "{name}: {head:?} is not the granted head");
                let it = item(&shape, stale, None);
                assert_eq!(it.verdict, Verdict::Pass(PassReason::Blocked), "{name}: {head:?}");
                assert!(it.cycle_grant.is_none());
            }
        }
    }

    #[test]
    fn an_outsider_s_a_bot_s_and_a_spent_grant_admit_nothing() {
        let shape = [CHANGES_REQUESTED, "loom:blocked"];
        let thread = cycle_cap_thread();
        for who in [
            comment(30, grant(H1, "x"), "drive-by", "User", "NONE"),
            bot(30, grant(H1, "x")),
            comment(30, grant(H1, "x"), "loom-self", "User", "NONE"),
        ] {
            let mut records = thread.clone();
            records.push(who.clone());
            assert!(markers(&records).cycle_grant.is_none(), "{who}");
            assert_eq!(
                item(&shape, markers(&records), None).verdict,
                Verdict::Pass(PassReason::Blocked)
            );
        }
        // Spent: a consumption record follows the grant, whether or not the
        // pass produced a head.
        let mut spent = thread.clone();
        spent.push(operator(30, grant(H1, "x")));
        spent.push(bot(31, format!("{CONSUMED_PREFIX}head={H1} routing=kept grant=30 -->\nspent")));
        let m = markers(&spent);
        assert!(m.cycle_grant.is_none() && m.grant_cycle.is_some());
        let it = item(&shape, m, None);
        assert_eq!(it.verdict, Verdict::Pass(PassReason::Blocked));
        assert!(it.cycle_grant.is_none());
    }

    #[test]
    fn the_grant_supersedes_the_recovery_pass_s_routing_and_no_other_hold() {
        let shape = [CHANGES_REQUESTED, "loom:blocked", OPERATOR];
        let mut thread = cycle_cap_thread();
        thread.push(bot(3, CAPPED_HOLD_RECOMMENDATION_MARKER.to_string()));
        assert_eq!(
            item(&shape, capped(&thread), None).verdict,
            Verdict::Pass(PassReason::Operator)
        );

        thread.push(operator(30, grant(H1, "")));
        let m = markers(&thread);
        assert!(m.capped_routed && m.cycle_grant.is_some());
        assert_eq!(
            item(&shape, m.clone(), None).verdict,
            Verdict::Step(Step::Doctor),
            "the routing is the cap's own, and the grant supersedes it"
        );
        let decision = r#"```decision
{"question":"Operator ruling needed","options":[{"id":"a","label":"A","why":"First."},{"id":"b","label":"B","why":"Second."}]}
```"#;
        let routed_for_decision = item(&shape, m.clone(), Some(decision));
        assert_eq!(routed_for_decision.verdict, Verdict::Pass(PassReason::Operator));
        assert!(routed_for_decision.cycle_grant.is_none());
        // An operator label with no recommendation on record is an
        // independent hold: the grant does not open it.
        let mut independent = cycle_cap_thread();
        independent.push(operator(30, grant(H1, "")));
        assert_eq!(
            item(&shape, markers(&independent), None).verdict,
            Verdict::Pass(PassReason::Operator)
        );
        // Nor a frozen PR, nor a park record newer than the hold.
        let rec = |by: &str, at: &str, reason: &str| {
            crate::park_record::render_park(&[], Some(by), Some(at), Some(reason))
        };
        let champion = rec(
            crate::champion_hold::HOLD_BY,
            "2026-11-30T22:59:34Z",
            "champion merge-risk hold",
        );
        let human = rec("human", "2026-12-05T04:27:21Z", "parked until after the tapeout");
        let superseded = format!("A change.\n\n{champion}\n\n{human}\n");
        assert_eq!(
            item(&[CHANGES_REQUESTED, "loom:blocked", "loom:frozen"], m.clone(), None).verdict,
            Verdict::Pass(PassReason::Frozen)
        );
        let it = item(&[CHANGES_REQUESTED, "loom:blocked"], m, Some(&superseded));
        assert_eq!(it.verdict, Verdict::Pass(PassReason::Blocked));
        assert!(it.cycle_grant.is_none());
    }

    #[test]
    fn sweep_cap_admits_one_scoped_repair_and_review_on_its_handback_head() {
        let sweep = r#"<!-- loom:park by=sweep at=2026-12-10T00:00:00Z reason="doctor cycle exhausted" -->"#;
        let champion = r#"<!-- loom:park by=champion at=2026-12-09T00:00:00Z reason="champion merge-risk hold" -->"#;
        for (hold, body) in [
            (false, sweep.to_owned()),
            (true, format!("{champion}\n{sweep}")),
        ] {
            let mut thread = cycle_cap_thread();
            if !hold {
                thread.remove(0);
            }
            thread.push(operator(30, grant(H1, "repair the relay")));
            let mut m = markers(&thread);
            m.bind_cycle_grant(Some(H1));
            let draw = item(&[CHANGES_REQUESTED, "loom:blocked"], m.clone(), Some(&body));
            assert_eq!(draw.verdict, Verdict::Step(Step::Doctor));
            assert_eq!(draw.cycle_grant.unwrap().id, 30);
            for independent in [
                r#"<!-- loom:park by=human reason="doctor cycle exhausted" -->"#,
                r#"<!-- loom:park by=sweep reason="waiting for data" -->"#,
                r#"<!-- loom:park Blocked by: #81 by=sweep reason="doctor cycle exhausted" -->"#,
            ] {
                let parked = format!("{body}\n{independent}");
                assert_eq!(
                    item(&[CHANGES_REQUESTED, "loom:blocked"], m.clone(), Some(&parked)).verdict,
                    Verdict::Pass(PassReason::Blocked)
                );
            }
            let receipt =
                format!("{CONSUMED_PREFIX}head={H1} routing=kept grant=30 result={H2} -->");
            thread.push(bot(31, receipt));
            let mut submitted = markers(&thread);
            submitted.bind_cycle_grant(Some(H2));
            assert_eq!(
                item(&[REVIEW_REQUESTED, "loom:blocked"], submitted, Some(&body)).verdict,
                Verdict::Step(Step::Judge)
            );
            if !hold {
                thread.retain(|r| r["id"] != 30);
                let mut deleted = markers(&thread);
                assert!(deleted.cycle_grant.is_none());
                deleted.bind_cycle_grant(Some(H2));
                assert_eq!(
                    item(&[REVIEW_REQUESTED, "loom:blocked"], deleted, Some(&body)).verdict,
                    Verdict::Step(Step::Judge),
                    "a completed handback survives deletion of the operator's grant"
                );
                let mut unrelated = markers(&thread);
                unrelated.bind_cycle_grant(Some(&"3".repeat(40)));
                assert_eq!(
                    item(&[REVIEW_REQUESTED, "loom:blocked"], unrelated, Some(&body)).verdict,
                    Verdict::Pass(PassReason::Blocked)
                );
            }
        }
    }

    #[test]
    fn a_blocking_review_caps_the_same_draw_before_any_cap_write() {
        let mut thread = cycle_cap_thread();
        thread.extend([
            operator(3, grant(H1, "repair")),
            bot(4, format!("{CONSUMED_PREFIX}head={H1} routing=kept grant=3 result={H2} -->")),
            bot(5, MERGE_RISK_HOLD_MARKER.into()),
            bot(6, format!("<!-- loom:verdict-sha sha={H2} verdict=changes-requested -->")),
        ]);
        let mut m = markers(&thread);
        assert!(!m.explicit_cycle_cap);
        assert!(m.grant_cycle.as_ref().unwrap().close_due(Some(H2)));
        m.bind_cycle_grant(Some(H2));
        let shape = [CHANGES_REQUESTED, "loom:blocked"];
        assert_eq!(item(&shape, m, None).verdict, Verdict::Pass(PassReason::Blocked));
        thread.push(operator(7, grant(H2, "second repair")));
        let mut fresh = markers(&thread);
        fresh.bind_cycle_grant(Some(H2));
        let draw = item(&shape, fresh, None);
        assert_eq!(draw.verdict, Verdict::Step(Step::Doctor));
        assert_eq!(draw.cycle_grant.unwrap().id, 7);
    }

    #[test]
    fn an_uncapped_pr_s_ordinary_doctor_step_carries_no_grant() {
        let thread = vec![
            bot(1, format!("{MERGE_RISK_HOLD_MARKER}\nheld")),
            operator(2, grant(H1, "x")),
        ];
        let m = markers(&thread);
        assert!(m.cycle_grant.is_some() && !m.doctor_cycle_capped);
        let it = item(&[CHANGES_REQUESTED, "loom:blocked"], m, None);
        assert_eq!(it.verdict, Verdict::Step(Step::Doctor));
        assert!(it.cycle_grant.is_none(), "the cap did not refuse it; nothing is consumed");
        // A capped PR staged for Judge is Judge's as before.
        let it = item(&[REVIEW_REQUESTED, "loom:blocked"], markers(&cycle_cap_thread()), None);
        assert_eq!(it.verdict, Verdict::Step(Step::Judge));
        assert!(it.cycle_grant.is_none());
    }

    #[test]
    fn a_grant_that_is_not_in_doctor_shape_is_ignored() {
        let mut thread = cycle_cap_thread();
        thread.push(operator(30, grant(H1, "x")));
        let m = markers(&thread);
        assert!(m.cycle_grant.is_some());
        for shape in [
            vec!["loom:pr", "loom:blocked"],
            vec![CHANGES_REQUESTED, "loom:blocked", "loom:sequenced"],
            vec![CHANGES_REQUESTED, "loom:blocked", "loom:frozen"],
        ] {
            let it = item(&shape, m.clone(), None);
            assert_ne!(it.verdict, Verdict::Step(Step::Doctor), "{shape:?}");
            assert!(it.cycle_grant.is_none(), "{shape:?}");
        }
    }

    /// The thread of a ratification PR the ee key kept rejecting, as
    /// gf180-comparator#554 and sky130-charge-pump#7 carried it on 2026-12-24
    /// (#17778). Every routing notice opens with the release marker (#16715),
    /// so the newest one ends the hold's episode, while the park record
    /// written under the first hold stays in the body. `cap`: the sweep's
    /// Doctor-cycle cap records; else the thrash bound's five blocked heads
    /// before the gather posts their record (#17167). Neither needs a sweep
    /// park in the body.
    fn routed_hold(cap: bool) -> Vec<Value> {
        let stamped = |id: u64, body: String, at: &str| {
            let mut record = bot(id, body);
            record["created_at"] = json!(at);
            record
        };
        let notice = format!("{HOLD_MARKER}\n<!-- champion:hold-state head={H1} -->");
        let routing = format!(
            "{RELEASED_MARKER}\n<!-- champion:hold-state head={H1} -->\n\
             <!-- champion:ratification-doctor head={H1} -->"
        );
        let cap_record = || format!("{DOCTOR_CYCLE_CAP_MARKER}\nparked");
        if cap {
            let day = "2026-12-22";
            vec![
                stamped(1, notice.clone(), &format!("{day}T15:11:22Z")),
                stamped(2, routing.clone(), &format!("{day}T15:21:18Z")),
                // A push re-arms the hold; the cap lands under it.
                stamped(3, notice, &format!("{day}T15:44:08Z")),
                stamped(4, cap_record(), &format!("{day}T15:45:38Z")),
                stamped(5, key("request-changes", 9), &format!("{day}T15:53:28Z")),
                stamped(6, cap_record(), &format!("{day}T15:53:34Z")),
                stamped(7, routing, &format!("{day}T15:55:21Z")),
                stamped(8, cap_record(), &format!("{day}T15:55:36Z")),
                stamped(
                    9,
                    CAPPED_HOLD_RECOMMENDATION_MARKER.to_string(),
                    &format!("{day}T17:14:23Z"),
                ),
            ]
        } else {
            let mut thread = vec![stamped(1, notice, "2026-12-20T20:27:15Z")];
            for head in 0..5 {
                thread.push(stamped(
                    2 + head as u64,
                    key("request-changes", head),
                    "2026-12-23T20:35:19Z",
                ));
            }
            thread.push(stamped(7, routing, "2026-12-23T20:36:41Z"));
            thread
        }
    }

    /// The cap alone, with no hold notice and no release anywhere on it.
    fn bare_cap(cap: bool) -> Vec<Value> {
        if cap {
            vec![bot(3, format!("{DOCTOR_CYCLE_CAP_MARKER}\nparked"))]
        } else {
            (0..5)
                .map(|head| bot(3 + head as u64, key("request-changes", head)))
                .collect()
        }
    }

    /// A PR `markers` describe, carrying `ls`.
    fn pull(markers: PullMarkers, ls: &[&str]) -> PullInput {
        PullInput {
            number: 21,
            labels: labels(ls),
            markers,
            ..PullInput::default()
        }
    }

    /// The hold's own park record, as `park-record apply` writes it.
    fn leftover_hold(at: Option<&str>) -> String {
        crate::park_record::render_park(
            &[],
            Some(crate::champion_hold::HOLD_BY),
            at,
            Some(crate::champion_hold::ratification::HOLD_REASON),
        )
    }

    const LEFTOVER_AT: &str = "2026-12-22T15:11:22Z";

    /// A body carrying each park record in `records`.
    fn parked(records: &[String]) -> String {
        let mut body = String::from("A change.");
        for record in records {
            body.push_str("\n\n");
            body.push_str(record);
        }
        body.push('\n');
        body
    }

    fn leftover() -> String {
        leftover_hold(Some(LEFTOVER_AT))
    }

    #[test]
    fn a_released_hold_s_leftover_park_record_does_not_refuse_a_standing_grant() {
        let shape = [CHANGES_REQUESTED, "loom:blocked"];
        let body = parked(&[leftover()]);
        for (name, cap) in [("cycle cap", true), ("thrash", false)] {
            let thread = routed_hold(cap);
            let capped = markers(&thread);
            assert!(!capped.champion_hold && capped.doctor_cycle_capped, "{name}");
            assert_eq!(capped.grant_park_refusal(&body), None, "{name}: the record is retired");
            // Without the grant the cap holds, as before.
            assert_eq!(
                item(&shape, capped, Some(&body)).verdict,
                Verdict::Pass(PassReason::Blocked),
                "{name}"
            );
            let mut granted = thread.clone();
            granted.push(operator(30, grant(H1, "EE findings F1-F3")));
            let mut m = markers(&granted);
            m.bind_cycle_grant(Some(H1));
            // The draw's reason the grant on `m` is refused, on a PR with
            // this body.
            let refusal = |m: &PullMarkers, ls: &[&str]| {
                PullInput {
                    body: Some(body.clone()),
                    ..pull(m.clone(), ls)
                }
                .grant_refusal(&labels(ls))
            };
            assert_eq!(refusal(&m, &shape), None, "{name}");
            // Exactly one Doctor step, carrying the grant to the spawn.
            let items = classify(&Inputs {
                pulls: vec![PullInput {
                    body: Some(body.clone()),
                    ..pull(m.clone(), &shape)
                }],
                ..Inputs::default()
            });
            assert_eq!(items.len(), 1, "{name}");
            assert_eq!(items[0].verdict, Verdict::Step(Step::Doctor), "{name}");
            assert_eq!(items[0].state, ItemState::Held, "{name}");
            assert_eq!(items[0].cycle_grant.as_ref().map(|g| g.id), Some(30), "{name}");

            // The record is retired by the trusted thread and by nothing
            // else: with no trusted notice or release, with only an
            // outsider's, or with no date, it stays a park.
            let notice = format!("{HOLD_MARKER}\nheld");
            let routing =
                format!("{RELEASED_MARKER}\n<!-- champion:ratification-doctor head={H1} -->");
            let outsider = |body: String| comment(40, body, "drive-by", "User", "NONE");
            let mut only_outsider = bare_cap(cap);
            only_outsider.extend([outsider(notice), outsider(routing)]);
            for (why, record, thread) in [
                ("no trusted marker", leftover(), bare_cap(cap)),
                ("only an outsider's", leftover(), only_outsider),
                ("no date on the record", leftover_hold(None), thread.clone()),
            ] {
                let body = parked(&[record]);
                let mut thread = thread;
                thread.push(operator(30, grant(H1, "x")));
                let refused = PullInput {
                    body: Some(body),
                    ..pull(markers(&thread), &shape)
                };
                assert_eq!(
                    refused.grant_refusal(&labels(&shape)),
                    Some("unreleased_hold_record"),
                    "{name}: {why}"
                );
                assert_eq!(
                    item(&shape, refused.markers, refused.body.as_deref()).verdict,
                    Verdict::Pass(PassReason::Blocked),
                    "{name}: {why}"
                );
            }
            // No record at all: `loom:blocked` is not the sweep's park to lift.
            let mut bare = bare_cap(cap);
            bare.push(operator(30, grant(H1, "x")));
            let bare = PullInput {
                body: Some(parked(&[])),
                ..pull(markers(&bare), &shape)
            };
            assert_eq!(bare.grant_refusal(&labels(&shape)), Some("no_sweep_park"), "{name}");

            // Independent parks beside the leftover still refuse the grant.
            for (why, independent) in [
                (
                    "human",
                    r#"<!-- loom:park by=human at=2026-12-23T04:27:21Z reason="parked until after the tapeout" -->"#,
                ),
                (
                    "blocker",
                    r#"<!-- loom:park Blocked by: #81 by=human at=2026-12-23T04:27:21Z reason="waiting for data" -->"#,
                ),
                (
                    "transient",
                    r#"<!-- loom:park by=builder at=2026-12-23T04:27:21Z transient="capacity:batch" attempt=1 until=2026-12-24T00:00:00Z" -->"#,
                ),
            ] {
                let parked = parked(&[leftover(), independent.to_string()]);
                let it = item(&shape, m.clone(), Some(&parked));
                assert_eq!(it.verdict, Verdict::Pass(PassReason::Blocked), "{name}: {why}");
                assert!(it.cycle_grant.is_none(), "{name}: {why}");
                assert_eq!(
                    PullInput {
                        body: Some(parked),
                        ..pull(m.clone(), &shape)
                    }
                    .grant_refusal(&labels(&shape)),
                    Some("independent_park"),
                    "{name}: {why}"
                );
            }

            // An operator label with no recommendation on record, a frozen PR
            // and a label shape the grant does not cover each name their
            // reason, and the step engine passes each as before.
            let held = [CHANGES_REQUESTED, "loom:blocked", OPERATOR];
            let over = |m: PullMarkers| {
                let it = item(&held, m.clone(), Some(&body));
                (refusal(&m, &held), it.verdict, it.cycle_grant.is_none())
            };
            // With the recovery pass's recommendation on record, the grant
            // supersedes the routing, as before.
            if cap {
                assert_eq!(over(m.clone()), (None, Verdict::Step(Step::Doctor), false), "{name}");
            }
            // An operator label with no recommendation on record is an
            // independent hold.
            let mut independent = thread.clone();
            if cap {
                independent.pop();
            }
            independent.push(operator(30, grant(H1, "x")));
            assert_eq!(
                over(markers(&independent)),
                (Some("operator_hold"), Verdict::Pass(PassReason::Operator), true),
                "{name}"
            );
            let frozen = [CHANGES_REQUESTED, "loom:blocked", "loom:frozen"];
            assert_eq!(refusal(&m, &frozen), Some("frozen_label"), "{name}");
            let it = item(&frozen, m.clone(), Some(&body));
            assert_eq!(it.verdict, Verdict::Pass(PassReason::Frozen), "{name}");
            assert!(it.cycle_grant.is_none(), "{name}");
            assert_eq!(
                refusal(&m, &[REVIEW_REQUESTED, "loom:blocked"]),
                Some("labels_not_grantable"),
                "{name}"
            );
            // A grant for another head, and a PR the cap no longer stops.
            let mut moved = m.clone();
            moved.bind_cycle_grant(Some(H2));
            assert!(moved.cycle_grant.is_none(), "{name}: the grant names another head");
            assert_eq!(
                item(&shape, moved, Some(&body)).verdict,
                Verdict::Pass(PassReason::Blocked),
                "{name}"
            );
            let uncapped = markers(&[
                bot(1, format!("{MERGE_RISK_HOLD_MARKER}\nheld")),
                operator(30, grant(H1, "x")),
            ]);
            assert_eq!(refusal(&uncapped, &shape), Some("cap_lifted"), "{name}");
        }
    }

    /// The handback of that pass puts the PR on Judge with the same leftover
    /// record: the step engine and Judge's queue both admit the review.
    #[test]
    fn a_granted_pass_hands_back_to_judge_over_a_released_hold_s_leftover_record() {
        let shape = [REVIEW_REQUESTED, "loom:blocked"];
        let body = parked(&[leftover()]);
        for (name, cap) in [("cycle cap", true), ("thrash", false)] {
            let mut thread = routed_hold(cap);
            thread.push(operator(30, grant(H1, "EE findings F1-F3")));
            // Still at the granted head: Doctor's pass is not Judge's.
            let mut pending = markers(&thread);
            pending.bind_cycle_grant(Some(H1));
            assert_eq!(
                item(&shape, pending, Some(&body)).verdict,
                Verdict::Pass(PassReason::Blocked),
                "{name}"
            );
            thread.push(bot(
                31,
                format!("{CONSUMED_PREFIX}head={H1} routing=kept grant=30 result={H2} -->"),
            ));
            let mut handed_back = markers(&thread);
            handed_back.bind_cycle_grant(Some(H2));
            assert!(handed_back.grant_review && !handed_back.champion_hold, "{name}");
            let it = item(&shape, handed_back.clone(), Some(&body));
            assert_eq!(it.verdict, Verdict::Step(Step::Judge), "{name}");
            assert!(it.cycle_grant.is_none(), "{name}");
            // An independent park, or a record no release covers, keeps it
            // blocked.
            let human = r#"<!-- loom:park by=human at=2026-12-23T04:27:21Z reason="parked until after the tapeout" -->"#;
            for (why, records) in [
                ("a person's park", vec![leftover(), human.to_string()]),
                ("an undated record", vec![leftover_hold(None)]),
            ] {
                assert_eq!(
                    item(&shape, handed_back.clone(), Some(&parked(&records))).verdict,
                    Verdict::Pass(PassReason::Blocked),
                    "{name}: {why}"
                );
            }
            // Judge's queue reads the same rule (`pr_planning::listing`).
            let release = crate::champion_hold::hold_releases(
                TrustedComments::filtered(&policy(), thread.clone()).records(),
            );
            let queue = |body: &str| {
                crate::champion_hold::grantable_park(
                    body,
                    handed_back.champion_hold,
                    handed_back.blocked_release_at,
                    &release,
                )
            };
            assert!(queue(&body), "{name}");
            assert!(!queue(&parked(&[leftover(), human.to_string()])), "{name}");
            assert!(!queue(&parked(&[leftover_hold(None)])), "{name}");
        }
    }
}

/// One launch runs in one environment: the host holding one value and a seat
/// the other holds neither pair.
#[test]
fn capabilities_split_across_environments_draw_nothing() {
    let inputs = Inputs {
        issues: vec![IssueInput {
            number: 13,
            labels: labels(&["loom:issue"]),
            capabilities: vec!["host-sudo".to_string(), "tailnet-access".to_string()],
            ..IssueInput::default()
        }],
        host: HostInput {
            held_capabilities: ["host-sudo".to_string()].into(),
            held_in_seats: vec![["tailnet-access".to_string()].into()],
            ..HostInput::default()
        },
        ..Inputs::default()
    };
    assert_eq!(classify(&inputs)[0].verdict, Verdict::Pass(PassReason::CapabilityMissing));
}
