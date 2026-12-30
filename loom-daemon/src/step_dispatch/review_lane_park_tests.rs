//! #15971: the repo-level breaker — the count, the park decision, the item's
//! marker, and the reconcile against a fake forge.

use super::*;
use crate::step_dispatch::item_draw::{weigh, Exclusion, ItemWeights, WeighContext};
use crate::work_finder::step_item::{Item, ItemState, Lane, Step, Verdict};

const CI: &str = "p0:0123456789abcdef";
const OTHER_CI: &str = "p0:fedcba9876543210";
const HEAD: &str = "1111111111111111111111111111111111111111";

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn held(ci: &str, comment: u64) -> Held {
    Held {
        ci: ci.into(),
        comment,
        began: at("2026-11-29T10:00:00Z"),
        head: HEAD.into(),
        count: 3,
        role: PassRole::Judge,
        failing: Vec::new(),
    }
}

fn holds_of(ci: &str, prs: &[u32]) -> Holds {
    let mut holds = Holds::default();
    for &pr in prs {
        holds.holds.insert(pr, held(ci, u64::from(pr)));
    }
    holds
}

fn row(number: u32, pr: bool, labels: &[&str], body: Option<&str>, author: &str) -> RestIssue {
    RestIssue {
        number,
        title: Some(format!("row {number}")),
        labels: labels.iter().map(ToString::to_string).collect(),
        created_at: None,
        updated_at: None,
        closed_at: None,
        state: "open".into(),
        body: body.map(ToString::to_string),
        author: Some(author.into()),
        author_association: None,
        is_pull_request: pr,
        comments: Some(0),
        open_sub_issues: None,
        labels_at: None,
        draft: false,
    }
}

#[derive(Default)]
struct FakeForge {
    created: Vec<(String, String, Vec<String>)>,
    comments: Vec<(u32, String)>,
    closed: Vec<u32>,
    next: u32,
    fail_create: bool,
    fail_close: bool,
}

impl FakeForge {
    fn new() -> Self {
        Self {
            next: 100,
            ..Default::default()
        }
    }
}

impl ParkForge for FakeForge {
    fn create(&mut self, title: &str, body: &str, labels: &[String]) -> Result<u32, String> {
        if self.fail_create {
            return Err("rate limited".into());
        }
        self.created
            .push((title.into(), body.into(), labels.to_vec()));
        self.next += 1;
        Ok(self.next - 1)
    }

    fn comment(&mut self, issue: u32, body: &str) -> Result<(), String> {
        self.comments.push((issue, body.into()));
        Ok(())
    }

    fn close(&mut self, issue: u32) -> Result<(), String> {
        if self.fail_close {
            return Err("500".into());
        }
        self.closed.push(issue);
        Ok(())
    }
}

fn step(
    issue: Option<u32>,
    pr: Option<u32>,
    step: Step,
    lane: Lane,
) -> crate::step_dispatch::item_draw::DrawInput {
    crate::step_dispatch::item_draw::DrawInput {
        item: Item {
            closes_issue: None,
            issue,
            pr,
            state: ItemState::Ready,
            verdict: Verdict::Step(step),
            lane,
            send_back: false,
            story_points: None,
            hold_auth: None,
            hold_observation: None,
            pr_review: false,
            operator_hold_issue: None,
            inputs: None,
            second_review: None,
            host_checkout: false,
            cycle_grant: None,
            required_capabilities: Vec::new(),
        },
        labels: Vec::new(),
        host_constraint: crate::host_affinity::HostConstraint::default(),
        created_at: Some(at("2026-10-01T00:00:00Z")),
        recheck_until: None,
        surface: None,
        stage_entry: None,
    }
}

fn weigh_ctx(parked: bool) -> WeighContext {
    WeighContext {
        now: at("2026-11-30T00:00:00Z"),
        build_backoff_engaged: false,
        pool_exhausted_roles: BTreeSet::new(),
        parked_roles: parked_roles(parked),
        host_id: "host-a".into(),
        workspace_idx: 0,
        cooldowns: Default::default(),
    }
}

#[test]
fn only_a_concluded_readable_failing_token_is_a_cause() {
    assert!(countable(CI));
    assert!(!countable(backstop::CI_UNREADABLE));
    assert!(
        !countable("p1:0123456789abcdef"),
        "a pending CI releases when it concludes: not a cause"
    );
    assert!(!countable(NOTHING_FAILING_TOKEN), "nothing failing is not a cause");
    // The constant is what `judge_backstop` itself mints for a green head.
    let green = backstop::head_ci(HEAD, |kind, _| {
        Some(if kind == backstop::CiRead::CheckRuns {
            serde_json::json!({"total_count": 0, "check_runs": []})
        } else {
            serde_json::json!({"state": "success", "statuses": []})
        })
    })
    .unwrap();
    assert_eq!(green.fingerprint, NOTHING_FAILING_TOKEN);
}

#[test]
fn the_breaker_trips_at_k_on_one_token_only_while_main_is_red() {
    let k = 5;
    assert!(decide(&holds_of(CI, &[1, 2, 3, 4]), k, true).is_none(), "K-1 never parks");
    let cause = decide(&holds_of(CI, &[1, 2, 3, 4, 5]), k, true).unwrap();
    assert_eq!((cause.ci.as_str(), cause.holds()), (CI, 5));
    assert_eq!(cause.prs.keys().copied().collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
    assert!(
        decide(&holds_of(CI, &[1, 2, 3, 4, 5]), k, false).is_none(),
        "a green main never parks"
    );

    // Tokens never combine, and uncountable ones never count.
    let mut split = holds_of(CI, &[1, 2, 3]);
    for pr in [4, 5, 6] {
        split.holds.insert(pr, held(OTHER_CI, u64::from(pr)));
    }
    assert!(decide(&split, k, true).is_none(), "differing tokens never combine");
    let mut mixed = holds_of(CI, &[1, 2, 3, 4]);
    mixed.holds.insert(5, held(backstop::CI_UNREADABLE, 5));
    mixed.holds.insert(6, held("p1:0123456789abcdef", 6));
    mixed.holds.insert(7, held(NOTHING_FAILING_TOKEN, 7));
    assert!(decide(&mixed, k, true).is_none());

    // Two causes past K: the one holding more PRs; a tie, the lower token.
    let mut two = holds_of(OTHER_CI, &[1, 2, 3, 4, 5]);
    for pr in [6, 7, 8, 9, 10] {
        two.holds.insert(pr, held(CI, u64::from(pr)));
    }
    assert_eq!(decide(&two, k, true).unwrap().ci, CI);
    two.holds.insert(11, held(OTHER_CI, 11));
    let bigger = decide(&two, k, true).unwrap();
    assert_eq!((bigger.ci.as_str(), bigger.holds()), (OTHER_CI, 6));
}

#[test]
fn the_map_keeps_what_a_partial_pass_did_not_read() {
    let mut holds = holds_of(CI, &[1, 2, 3]);
    // PR 1 left `loom:operator`; PR 2 stands (same record); PR 3's read was
    // skipped; PR 4 is newly read standing.
    holds.observe(&BTreeSet::from([2, 3, 4]), [(2, Some(held(CI, 2))), (4, Some(held(CI, 4)))]);
    assert_eq!(holds.holds.keys().copied().collect::<Vec<_>>(), vec![2, 3, 4]);
    assert_eq!(holds.len(), 3);
    // A read with no standing record, or a lift, drops the entry.
    holds.observe(&BTreeSet::from([2, 3, 4]), [(3, None)]);
    assert_eq!(holds.holds.keys().copied().collect::<Vec<_>>(), vec![2, 4]);

    // The same record read again without its CI answer keeps what it learned;
    // a newer record starts clean.
    let mut learned = Holds::default();
    let mut with_ci = held(CI, 9);
    with_ci.failing = vec!["lint=failure".into()];
    learned.observe(&BTreeSet::from([9]), [(9, Some(with_ci))]);
    learned.observe(&BTreeSet::from([9]), [(9, Some(held(CI, 9)))]);
    assert_eq!(learned.get(9).unwrap().failing, vec!["lint=failure".to_string()]);
    learned.observe(&BTreeSet::from([9]), [(9, Some(held(CI, 10)))]);
    assert!(learned.get(9).unwrap().failing.is_empty());

    // No held PR at all: the map empties.
    let empty: Vec<(u32, Option<Held>)> = Vec::new();
    learned.observe(&BTreeSet::new(), empty);
    assert!(learned.is_empty());
}

#[test]
fn the_item_is_found_by_its_marker_line() {
    assert_eq!(marker(CI), "<!-- loom:review-lane-parked ci=p0:0123456789abcdef -->");
    assert_eq!(body_ci(&format!("Operator reason: …\n\n{}\n\nprose", marker(CI))), Some(CI));
    assert_eq!(
        body_ci("see <!-- loom:review-lane-parked ci=x --> inline"),
        None,
        "a marker quoted mid-sentence is not one"
    );
    assert_eq!(body_ci(&marker("")), None);
    let rows = [
        row(10, false, &["loom:operator"], Some(&format!("{}\nbody", marker(CI))), "app"),
        row(11, true, &["loom:operator"], Some(&marker(CI)), "app"),
        row(12, false, &[], Some(&marker(OTHER_CI)), "app"),
        row(13, false, &["loom:operator"], Some(&marker(OTHER_CI)), "outsider"),
        row(14, false, &["loom:operator"], Some("no marker"), "app"),
    ];
    let open = open_items(&rows, |r| r.author.as_deref() == Some("app"));
    assert_eq!(open, vec![(10, CI)]);
}

#[test]
fn the_park_keeps_exactly_judge_and_doctor_out() {
    assert_eq!(PARKED_ROLES, [Step::Judge.role(), Step::Doctor.role()]);
    assert_eq!(parked_roles(true), BTreeSet::from(["judge".to_string(), "doctor".to_string()]));
    assert!(parked_roles(false).is_empty());
    // On `pick.decision` the exclusion is an operator hold, like `Pass(Operator)`.
    assert_eq!(
        crate::telemetry::kinds::pick_decision::PickSkipReason::from_exclusion(
            Exclusion::ReviewLaneParked
        ),
        crate::telemetry::kinds::pick_decision::PickSkipReason::OperatorHold
    );
}

/// The AC's replay: a red `main`, K+1 PRs held on one `ci=` token → one repo
/// item, Judge and Doctor excluded, Builder not; `main` green → the lane is
/// drawn again.
#[test]
fn replay_one_item_a_parked_lane_and_a_lane_drawn_again() {
    let k = DEFAULT_K;
    let prs: Vec<u32> = (1..=u32::try_from(k).unwrap() + 1).collect();
    let holds = holds_of(CI, &prs);
    let mut forge = FakeForge::new();
    let mut mem = Memory::default();

    // Tick 1, main red: the breaker trips, one item is filed, the lane parks.
    let want = decide(&holds, k, true).unwrap();
    let (applied, park) = reconcile(Some(&mut forge), Some(want.clone()), &[], false, k, &mut mem);
    assert_eq!(
        applied,
        vec![
            Applied::Parked {
                ci: CI.into(),
                holds: k + 1
            },
            Applied::Filed {
                ci: CI.into(),
                issue: 100
            }
        ]
    );
    let cause = park.clone().unwrap();
    let (title, body, labels) = &forge.created[0];
    assert_eq!(labels, &[backstop::OPERATOR_LABEL.to_string()]);
    assert_eq!(body_ci(body), Some(CI));
    assert!(title.starts_with("Review lane parked: main red"), "{title}");
    for pr in &prs {
        assert!(body.contains(&format!("| #{pr} |")), "{body}");
    }
    assert!(body.contains("reviewLaneParkHolds"), "{body}");

    // The draw: Judge and Doctor leave the pool with the park's token; a
    // Builder, a Curator and a red-main fix's own review stay.
    let inputs = [
        step(Some(50), Some(50), Step::Judge, Lane::Normal),
        step(Some(51), Some(51), Step::Doctor, Lane::Normal),
        step(Some(52), None, Step::Builder, Lane::Normal),
        step(Some(53), None, Step::Curator, Lane::Normal),
        step(Some(54), Some(54), Step::Judge, Lane::RedMain),
    ];
    let w = weigh(&inputs, &weigh_ctx(park.is_some()), &ItemWeights::default());
    assert_eq!(w.excluded.get(&Exclusion::ReviewLaneParked), Some(&2));
    assert_eq!(Exclusion::ReviewLaneParked.as_str(), "review_lane_parked");
    let pooled: Vec<u32> = w.pool.iter().map(|c| c.target()).collect();
    assert_eq!(pooled, vec![52, 53, 54]);

    // Tick 2: the same cause, the item open — nothing filed, no second edge.
    let open = vec![(100, CI.to_string())];
    let (applied, park) =
        reconcile(Some(&mut forge), Some(cause.clone()), &open, false, k, &mut mem);
    assert_eq!(applied, vec![]);
    assert!(park.is_some());
    // A second daemon, with no memory, finds the item by its marker.
    let (applied, park) =
        reconcile(Some(&mut forge), Some(cause.clone()), &open, false, k, &mut Memory::default());
    assert_eq!(
        applied,
        vec![Applied::Parked {
            ci: CI.into(),
            holds: k + 1
        }]
    );
    assert!(park.is_some());
    assert_eq!(forge.created.len(), 1, "exactly one repo item");

    // Tick 3: main green → the lane is drawn again, and the daemon closes its item.
    assert!(decide(&holds, k, false).is_none());
    let (applied, park) = reconcile(Some(&mut forge), None, &open, false, k, &mut mem);
    assert_eq!(
        applied,
        vec![
            Applied::Unparked {
                ci: CI.into(),
                why: UnparkWhy::Cleared
            },
            Applied::Closed {
                ci: CI.into(),
                issue: 100,
                why: UnparkWhy::Cleared
            }
        ]
    );
    assert!(park.is_none());
    assert_eq!(forge.closed, vec![100]);
    assert!(forge.comments[0].1.contains("no longer reads red"), "{:?}", forge.comments);
    let w = weigh(&inputs, &weigh_ctx(park.is_some()), &ItemWeights::default());
    assert_eq!(w.pool.len(), 5, "the lane is drawn again");
}

#[test]
fn a_human_closing_the_item_unparks_the_token_until_it_stops_tripping() {
    let k = 5;
    let want = || decide(&holds_of(CI, &[1, 2, 3, 4, 5]), k, true);
    let mut forge = FakeForge::new();
    let mut mem = Memory::default();
    let open = vec![(100, CI.to_string())];
    let (_, park) = reconcile(Some(&mut forge), want(), &[], false, k, &mut mem);
    assert!(park.is_some());
    reconcile(Some(&mut forge), want(), &open, false, k, &mut mem);

    // The item a listing showed is gone from a fresh one: a human closed it.
    let (applied, park) = reconcile(Some(&mut forge), want(), &[], false, k, &mut mem);
    assert_eq!(
        applied,
        vec![Applied::Unparked {
            ci: CI.into(),
            why: UnparkWhy::OperatorClosed
        }]
    );
    assert!(park.is_none(), "the lane is drawn again");
    assert!(forge.closed.is_empty(), "the human already closed it");

    // Still tripping: no re-park, no new item.
    let (applied, park) = reconcile(Some(&mut forge), want(), &[], false, k, &mut mem);
    assert_eq!((applied, park.is_some(), forge.created.len()), (vec![], false, 1));

    // A stale listing is not read as a close.
    let mut stale_forge = FakeForge::new();
    let mut stale_mem = Memory::default();
    reconcile(Some(&mut stale_forge), want(), &[], false, k, &mut stale_mem);
    reconcile(Some(&mut stale_forge), want(), &open, false, k, &mut stale_mem);
    let (applied, park) = reconcile(None::<&mut FakeForge>, want(), &[], true, k, &mut stale_mem);
    assert!(applied.is_empty() && park.is_some(), "{applied:?}");

    // The count drops below K: the suppression clears …
    let (applied, park) = reconcile(Some(&mut forge), None, &[], false, k, &mut mem);
    assert_eq!((applied, park.is_some()), (vec![], false));
    // … and K again parks afresh, with a new item.
    let (_, park) = reconcile(Some(&mut forge), want(), &[], false, k, &mut mem);
    assert_eq!(forge.created.len(), 2);
    assert!(park.is_some());
}

#[test]
fn a_new_cause_closes_the_old_item_and_files_its_own() {
    let k = 3;
    let first = decide(&holds_of(CI, &[1, 2, 3]), k, true);
    let second = decide(&holds_of(OTHER_CI, &[4, 5, 6]), k, true);
    let open = vec![(100, CI.to_string())];
    let mut forge = FakeForge::new();
    let mut mem = Memory::default();
    reconcile(Some(&mut forge), first.clone(), &[], false, k, &mut mem);
    let (applied, park) = reconcile(Some(&mut forge), second.clone(), &open, false, k, &mut mem);
    assert_eq!(
        applied,
        vec![
            Applied::Unparked {
                ci: CI.into(),
                why: UnparkWhy::CauseChanged
            },
            Applied::Parked {
                ci: OTHER_CI.into(),
                holds: 3
            },
            Applied::Filed {
                ci: OTHER_CI.into(),
                issue: 101
            },
            Applied::Closed {
                ci: CI.into(),
                issue: 100,
                why: UnparkWhy::CauseChanged
            }
        ]
    );
    assert_eq!(park.map(|c| c.ci), Some(OTHER_CI.to_string()));
    assert_eq!(forge.closed, vec![100]);

    // On a stale listing nothing is written: the new item waits for a fresh one.
    let mut stale_forge = FakeForge::new();
    let mut stale_mem = Memory::default();
    reconcile(Some(&mut stale_forge), first, &[], false, k, &mut stale_mem);
    let (applied, park) = reconcile(None::<&mut FakeForge>, second, &open, true, k, &mut stale_mem);
    assert_eq!(
        applied,
        vec![
            Applied::Unparked {
                ci: CI.into(),
                why: UnparkWhy::CauseChanged
            },
            Applied::Parked {
                ci: OTHER_CI.into(),
                holds: 3
            }
        ]
    );
    assert!(park.is_some());
    assert!(stale_forge.closed.is_empty() && stale_forge.created.len() == 1);
    assert_eq!(stale_mem.parked.as_ref().unwrap().item, None);
    // The fresh tick files it.
    let second = decide(&holds_of(OTHER_CI, &[4, 5, 6]), k, true);
    let (applied, _) = reconcile(Some(&mut stale_forge), second, &[], false, k, &mut stale_mem);
    assert_eq!(
        applied,
        vec![Applied::Filed {
            ci: OTHER_CI.into(),
            issue: 101
        }]
    );
}

#[test]
fn a_second_item_of_the_same_cause_is_closed_as_a_duplicate() {
    let want = decide(&holds_of(CI, &[1, 2, 3, 4, 5]), 5, true);
    let mut forge = FakeForge::new();
    let mut mem = Memory::default();
    let open = vec![(101, CI.to_string()), (100, CI.to_string())];
    let (applied, park) = reconcile(Some(&mut forge), want, &open, false, 5, &mut mem);
    assert_eq!(
        applied,
        vec![
            Applied::Parked {
                ci: CI.into(),
                holds: 5
            },
            Applied::ClosedDuplicate {
                ci: CI.into(),
                issue: 101,
                of: 100
            }
        ]
    );
    assert!(park.is_some());
    assert_eq!(forge.closed, vec![101]);
    assert!(forge.created.is_empty(), "the older item stands");
    let parked = mem.parked.as_ref().unwrap();
    assert_eq!((parked.item, parked.seen), (Some(100), true), "the older one is kept");
}

#[test]
fn a_failed_file_is_retried_and_never_repeated() {
    let k = 5;
    let want = || decide(&holds_of(CI, &[1, 2, 3, 4, 5]), k, true);
    let mut forge = FakeForge {
        fail_create: true,
        ..FakeForge::new()
    };
    let mut mem = Memory::default();
    let (applied, park) = reconcile(Some(&mut forge), want(), &[], false, k, &mut mem);
    assert_eq!(
        applied,
        vec![Applied::Parked {
            ci: CI.into(),
            holds: 5
        }]
    );
    assert!(park.is_some(), "the lane parks whether or not the item could be filed");
    assert_eq!(mem.parked.as_ref().unwrap().item, None);

    // Filed once the forge answers; filed but not yet seen, it is not repeated.
    forge.fail_create = false;
    let (applied, _) = reconcile(Some(&mut forge), want(), &[], false, k, &mut mem);
    assert_eq!(
        applied,
        vec![Applied::Filed {
            ci: CI.into(),
            issue: 100
        }]
    );
    let (applied, park) = reconcile(Some(&mut forge), want(), &[], false, k, &mut mem);
    assert!(applied.is_empty() && park.is_some(), "{applied:?}");
    assert_eq!(forge.created.len(), 1);
}

#[test]
fn a_failed_close_is_retried_and_posts_nothing_until_it_lands() {
    let k = 5;
    let want = decide(&holds_of(CI, &[1, 2, 3, 4, 5]), k, true);
    let open = vec![(100, CI.to_string())];
    let mut forge = FakeForge::new();
    let mut mem = Memory::default();
    reconcile(Some(&mut forge), want, &open, false, k, &mut mem);
    forge.fail_close = true;
    let (applied, park) = reconcile(Some(&mut forge), None, &open, false, k, &mut mem);
    assert_eq!(
        applied,
        vec![Applied::Unparked {
            ci: CI.into(),
            why: UnparkWhy::Cleared
        }]
    );
    assert!(park.is_none());
    assert!(forge.comments.is_empty(), "a close that failed posts nothing");
    forge.fail_close = false;
    let (applied, _) = reconcile(Some(&mut forge), None, &open, false, k, &mut mem);
    assert_eq!(
        applied,
        vec![Applied::Closed {
            ci: CI.into(),
            issue: 100,
            why: UnparkWhy::Cleared
        }]
    );
    assert_eq!(forge.closed, vec![100]);
    assert_eq!(forge.comments.len(), 1);
}

#[test]
fn the_item_body_names_the_failing_checks_once_known() {
    let mut holds = holds_of(CI, &[1, 2, 3]);
    holds.holds.get_mut(&1).unwrap().failing = vec!["lint=failure".into(), "CI=failure".into()];
    let cause = decide(&holds, 3, true).unwrap();
    assert_eq!(cause.failing, vec!["lint=failure".to_string(), "CI=failure".to_string()]);
    let body = body_for(&cause, 3);
    assert!(body.contains("`lint=failure`, `CI=failure`"), "{body}");
    assert!(body.starts_with("Operator reason: decision — "), "{body}");
    assert_eq!(title_for(&cause), "Review lane parked: main red, 3 PRs held for one cause");
    // Unknown: the token stands in.
    let blind = decide(&holds_of(CI, &[1, 2, 3]), 3, true).unwrap();
    assert!(body_for(&blind, 3).contains(&format!("CI token `{CI}`")));
    assert_eq!(
        close_comment(UnparkWhy::Cleared, 5),
        "`main` no longer reads red, or fewer than 5 PRs are held on this cause. The review lane \
         is drawn again; closed by the daemon (#15971)."
    );
    assert_eq!(close_comment(UnparkWhy::OperatorClosed, 5), "");
    assert_eq!(UnparkWhy::CauseChanged.as_str(), "cause_changed");
}

#[test]
fn every_change_is_one_review_lane_park_span() {
    use crate::observability::ops::capture;
    let (_, captured) = capture::capture(|| {
        emit("o/r", CI, 6, "parked", Some(100));
        emit("o/r", CI, 0, "unparked", None);
    });
    assert_eq!(captured.spans.len(), 2);
    let span = &captured.spans[0];
    assert_eq!(span.name.as_str(), "review_lane.park");
    let attr = |k: &str| span.attributes.get(k).map(String::as_str);
    assert_eq!(attr("loom.repo"), Some("o/r"));
    assert_eq!(attr("loom.review_lane_park.ci"), Some(CI));
    assert_eq!(attr("loom.review_lane_park.holds"), Some("6"));
    assert_eq!(attr("loom.review_lane_park.action"), Some("parked"));
    assert_eq!(attr("loom.issue"), Some("100"));
    let span = &captured.spans[1];
    let attr = |k: &str| span.attributes.get(k).map(String::as_str);
    assert_eq!(attr("loom.review_lane_park.action"), Some("unparked"));
    assert_eq!(attr("loom.issue"), None);
    // The keys are on the export allowlist, so the collector keeps them.
    for key in [
        "loom.review_lane_park.ci",
        "loom.review_lane_park.holds",
        "loom.review_lane_park.action",
    ] {
        assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key), "{key}");
    }
}

#[test]
fn only_a_file_or_a_close_needs_the_forge() {
    let cause = |prs: &[u32]| decide(&holds_of(CI, prs), 3, true).unwrap();
    assert!(needs_write(&Action::Park {
        cause: cause(&[1, 2, 3]),
        item: None
    }));
    assert!(!needs_write(&Action::Park {
        cause: cause(&[1, 2, 3]),
        item: Some(9)
    }));
    assert!(needs_write(&Action::Stay {
        cause: cause(&[1, 2, 3]),
        item: None
    }));
    assert!(!needs_write(&Action::Stay {
        cause: cause(&[1, 2, 3]),
        item: Some(9)
    }));
    assert!(needs_write(&Action::Close {
        issue: 9,
        ci: CI.into(),
        why: UnparkWhy::Cleared
    }));
    assert!(needs_write(&Action::CloseDuplicate {
        issue: 10,
        ci: CI.into(),
        of: 9
    }));
    assert!(!needs_write(&Action::Unpark {
        ci: CI.into(),
        why: UnparkWhy::Cleared
    }));
}

#[test]
fn observe_holds_folds_into_the_repo_map() {
    let slug = format!("o/r-{}", std::process::id());
    let held_prs = BTreeSet::from([7u32]);
    observe_holds(&slug, &held_prs, [(7, Some(held(CI, 1)))]);
    let maps = held_maps().lock().unwrap();
    assert_eq!(maps[&slug].holds.keys().copied().collect::<Vec<_>>(), vec![7]);
    drop(maps);
    observe_holds(&slug, &BTreeSet::new(), []);
    let maps = held_maps().lock().unwrap();
    assert!(maps[&slug].is_empty());
}

#[test]
fn a_cold_or_cut_short_map_is_not_a_cleared_cause() {
    // Never observed: not settled, so an absent cause is "not observed".
    let cold = Holds::default();
    assert!(!cold.settled());
    assert!(lapsed(&cold, None));

    // Six held, the budget read four: two PRs unaccounted for.
    let all: BTreeSet<u32> = (1..=6).collect();
    let mut holds = Holds::default();
    holds.observe(&all, (1..=4).map(|pr| (pr, Some(held(CI, u64::from(pr))))));
    assert!(!holds.settled());
    assert!(decide(&holds, 5, true).is_none());
    assert!(lapsed(&holds, None));

    // The next pass reads the rest: settled, and the cause shows.
    holds.observe(&all, (5..=6).map(|pr| (pr, Some(held(CI, u64::from(pr))))));
    assert!(holds.settled());
    let cause = decide(&holds, 5, true);
    assert!(cause.is_some());
    assert!(!lapsed(&holds, cause.as_ref()));

    // A settled map with no cause is a real clear; a read without a standing
    // record also accounts for its PR.
    let mut calm = Holds::default();
    calm.observe(&BTreeSet::from([1, 2]), [(1, None), (2, None)]);
    assert!(calm.settled() && !lapsed(&calm, None));
    let mut empty = Holds::default();
    empty.observe(&BTreeSet::new(), []);
    assert!(empty.settled());
}
