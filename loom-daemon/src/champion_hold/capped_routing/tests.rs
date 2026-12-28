//! The capped-hold routing rule on the two threads that stranded (#17616).

use super::*;
use crate::champion_hold::doctor_grant::{consumed_body, handback_body, read, Grant, Reading};
use crate::champion_hold::DOCTOR_CYCLE_CAP_MARKER;
use crate::comment_trust::TrustPolicy;

const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333";
const BLOCK: &str = "o/r#21";

fn policy() -> TrustPolicy {
    TrustPolicy::new(
        crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
        Some("loom-self[bot]".to_string()),
        Vec::new(),
    )
}

/// A thread under construction: each record is one minute after the last.
#[derive(Default, Clone)]
struct Thread(Vec<Value>);

impl Thread {
    fn push(mut self, login: &str, kind: &str, assoc: &str, body: &str) -> Self {
        let at = format!("2026-12-20T00:{:02}:00Z", self.0.len());
        self.0.push(serde_json::json!({
            "id": 100 + self.0.len() as u64,
            "body": body,
            "user": {"login": login, "type": kind},
            "author_association": assoc,
            "created_at": at,
            "updated_at": at,
        }));
        self
    }

    fn bot(self, body: &str) -> Self {
        self.push("loom-self[bot]", "Bot", "NONE", body)
    }

    fn hold(self) -> Self {
        self.bot("<!-- champion:merge-risk-hold -->\nheld")
    }

    fn cap(self) -> Self {
        self.bot(&format!("{DOCTOR_CYCLE_CAP_MARKER}\nParked"))
    }

    fn recommendation(self) -> Self {
        self.bot(&format!("{CAPPED_HOLD_RECOMMENDATION_MARKER}\nreview, close or release"))
    }

    fn blocked(self, head: &str) -> Self {
        self.bot(&format!("<!-- loom:verdict-sha sha={head} verdict=changes-requested -->"))
    }

    /// An operator's grant at `head`, not yet consumed.
    fn grant(self, head: &str) -> Self {
        self.push(
            "rjwalters",
            "User",
            "OWNER",
            &format!("<!-- loom:doctor-cycle-grant head={head} -->\nthe bias relay only"),
        )
    }

    /// The grant at `head`, its receipt (`removed`: the consumption took
    /// `loom:operator` off), and Doctor's hand-back of `result`.
    fn cycle(self, head: &str, removed: bool, result: &str) -> Self {
        let thread = self.grant(head);
        let grant = Grant {
            head: head.into(),
            scope: "the bias relay only".into(),
            id: thread.0.last().unwrap()["id"].as_u64().unwrap(),
            by: "rjwalters".into(),
            at: thread.0.len() - 1,
        };
        let receipt = handback_body(&consumed_body(&grant, removed), grant.id, result).unwrap();
        thread.bot(&receipt)
    }

    /// The grant close put the label back: the newest receipt reads
    /// `routing=restored`, edited thirty seconds after the last record.
    fn restored(mut self) -> Self {
        let at = format!("2026-12-20T00:{:02}:30Z", self.0.len() - 1);
        let receipt = self
            .0
            .iter_mut()
            .rev()
            .find(|r| doctor_grant::parse_consumed(r["body"].as_str().unwrap()).is_some())
            .unwrap();
        receipt["body"] = doctor_grant::restored_body(receipt["body"].as_str().unwrap())
            .unwrap()
            .into();
        receipt["updated_at"] = at.into();
        self
    }

    fn bodies(&self) -> Vec<&str> {
        self.0.iter().map(|r| r["body"].as_str().unwrap()).collect()
    }

    fn records(&self) -> Vec<crate::champion_hold::Record<'_>> {
        self.0.iter().map(crate::champion_hold::Record).collect()
    }

    fn reading(&self) -> Reading {
        read(&self.0, &policy(), BLOCK)
    }

    fn at(&self, head: &str) -> CappedRouting {
        capped_routing(&self.0, &self.reading(), head)
    }
}

/// #17200: hold, two cap records, the recommendation, a grant consumed with
/// the label already off (`routing=kept`), and the cycle's blocking review.
fn pr_17200() -> Thread {
    Thread::default()
        .hold()
        .cap()
        .cap()
        .recommendation()
        .cycle(H1, false, H2)
        .blocked(H2)
        .cap()
}

/// #17475: the same, with a fresh hold notice on the head the cycle produced
/// and two cap records one second apart.
fn pr_17475() -> Thread {
    Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, false, H2)
        .hold()
        .blocked(H2)
        .cap()
        .cap()
}

#[test]
fn a_first_cap_routes_once() {
    let capped = Thread::default().hold().cap();
    assert_eq!(capped.at(H1), CappedRouting::Route);
    // Two records for one park, both before the pass ran.
    assert_eq!(capped.clone().cap().at(H1), CappedRouting::Route);
    // The recommendation stands and no cap record follows it: Test 3 of
    // `test-champion-capped-hold-routing.sh`.
    assert_eq!(capped.recommendation().at(H1), CappedRouting::Routed);
    // No record this reader recognises: the caller decides the scope.
    assert_eq!(Thread::default().hold().at(H1), CappedRouting::Route);
}

#[test]
fn a_cap_after_a_spent_grant_that_kept_the_routing_is_routed_again() {
    for (name, thread) in [("#17200", pr_17200()), ("#17475", pr_17475())] {
        let cycle = thread.reading().consumed.unwrap();
        assert!(!cycle.routing_removed, "{name}: the receipt reads routing=kept");
        assert!(cycle.blocked_at_current(Some(H2)), "{name}: the cycle ended blocked");
        assert!(!cycle.routing_due_at(Some(H2)), "{name}: the close restores nothing");
        assert_eq!(thread.at(H2), CappedRouting::Route, "{name}");

        // Once per episode: the new recommendation settles it, on every
        // later pass, whatever became of `loom:operator` (the label is not
        // an input).
        let routed = thread.recommendation();
        assert_eq!(routed.at(H2), CappedRouting::Routed, "{name}");
        // A late copy of the same park's cap record is not a new episode.
        assert_eq!(routed.clone().cap().at(H2), CappedRouting::Routed, "{name}");

        // The next granted cycle that ends at the cap is the next episode.
        let again = routed.cycle(H2, false, H3).blocked(H3).cap();
        assert_eq!(again.at(H3), CappedRouting::Route, "{name}");
    }
}

#[test]
fn a_fresh_hold_notice_admits_doctor_like_a_grant() {
    // Routed, released and worked again, then held and capped once more.
    let reheld = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .hold()
        .blocked(H2);
    assert_eq!(reheld.at(H2), CappedRouting::Routed, "held again, not capped again");
    assert_eq!(reheld.cap().at(H2), CappedRouting::Route);
}

#[test]
fn the_grant_close_owns_the_routing_it_took_off() {
    // The consumption removed `loom:operator`; the cycle ended blocked.
    let closing = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .blocked(H2)
        .cap();
    assert!(closing.reading().consumed.unwrap().routing_due_at(Some(H2)));
    assert_eq!(closing.at(H2), CappedRouting::Restoring, "the close adds the label");

    // The close ran. One routing for the episode: a person who clears the
    // label afterwards is not sent a second recommendation.
    let closed = closing.clone().restored();
    assert_eq!(closed.at(H2), CappedRouting::Routed);

    // The label went back before the thrash record was posted.
    let early = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .blocked(H2)
        .restored()
        .cap();
    assert_eq!(early.at(H2), CappedRouting::Routed);

    // A later head the close is not owed at: the pass routes it instead.
    assert!(!closing.reading().consumed.unwrap().routing_due_at(Some(H3)));
    assert_eq!(closing.at(H3), CappedRouting::Route);

    // The restored routing covers its own episode only.
    let next = closed.clone().cycle(H2, false, H3).blocked(H3).cap();
    assert_eq!(next.at(H3), CappedRouting::Route);
    let reheld = closed.hold().blocked(H3).cap();
    assert_eq!(reheld.at(H3), CappedRouting::Route);
}

#[test]
fn a_grant_since_the_cap_is_left_to_run() {
    // Capped again, and the operator granted before the pass ran.
    let granted = pr_17200().grant(H2);
    assert_eq!(granted.at(H2), CappedRouting::Granted, "the grant stands at the head");
    assert_eq!(granted.at(H3), CappedRouting::Route, "an expired grant answers nothing");

    // Its receipt follows the cap: the cycle is running, or ended uncapped.
    let running = pr_17200().cycle(H2, false, H3);
    assert_eq!(running.at(H3), CappedRouting::Granted);
    assert_eq!(running.blocked(H3).cap().at(H3), CappedRouting::Route);

    // The first routing was cleared and a cycle granted: nothing is owed
    // until a cap record follows the receipt.
    let first = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, false, H2);
    assert_eq!(first.at(H2), CappedRouting::Granted);
    assert_eq!(first.blocked(H2).at(H2), CappedRouting::Granted, "blocked, no cap record yet");
}

#[test]
fn only_trusted_records_are_read() {
    // The caller passes trusted records; an outsider's cap marker never
    // reaches this reader, so it cannot ask for a routing.
    let routed = Thread::default().hold().cap().recommendation();
    let spammed = routed.clone().cycle(H1, false, H2).push(
        "drive-by",
        "User",
        "NONE",
        &format!("{DOCTOR_CYCLE_CAP_MARKER}\nParked"),
    );
    let trusted = policy()
        .trusted_listing(serde_json::to_string(&spammed.0).unwrap().as_bytes())
        .unwrap();
    assert_eq!(trusted.len(), spammed.0.len() - 1);
    assert_eq!(
        capped_routing(&trusted, &read(&trusted, &policy(), BLOCK), H2),
        CappedRouting::Granted
    );
    // A quoted marker is prose.
    let quoted = routed
        .cycle(H1, false, H2)
        .bot(&format!("see {DOCTOR_CYCLE_CAP_MARKER}"));
    assert_eq!(quoted.at(H2), CappedRouting::Granted);
}

#[test]
fn the_tokens_are_the_verbs_contract() {
    let tokens: Vec<_> = [
        CappedRouting::Route,
        CappedRouting::Routed,
        CappedRouting::Restoring,
        CappedRouting::Granted,
        CappedRouting::Ineligible,
    ]
    .into_iter()
    .map(CappedRouting::token)
    .collect();
    assert_eq!(tokens, ["route", "routed", "restoring", "granted", "ineligible"]);
}

#[test]
fn a_later_edit_of_an_old_receipt_does_not_answer_a_newer_cap() {
    // The first cycle's close restored the label. A second grant, consumed
    // with the label already off, ends at the cap again.
    let next = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .blocked(H2)
        .cap()
        .restored()
        .cycle(H2, false, H3)
        .blocked(H3)
        .cap();
    assert_eq!(next.at(H3), CappedRouting::Route);

    // Someone rewords the first receipt afterwards: `updated_at` now follows
    // the new cap, and the restoration still answers its own cycle only.
    let mut edited = next.clone();
    let old = edited
        .0
        .iter_mut()
        .find(|r| doctor_grant::restored_routing(r["body"].as_str().unwrap()))
        .unwrap();
    old["updated_at"] = "2026-12-21T00:00:00Z".into();
    assert_eq!(edited.at(H3), CappedRouting::Route);

    // The new episode's own recommendation is what settles it.
    assert_eq!(edited.recommendation().at(H3), CappedRouting::Routed);
}

#[test]
fn a_later_edit_of_a_restored_receipt_does_not_answer_a_fresh_holds_cap() {
    // The review of `6237c390f`: the cycle's close restored the label, and no
    // second grant follows. A fresh hold notice admits Doctor, a blocking
    // review at a new head caps the PR again: a new episode, owed a routing.
    let ended_at_the_cap = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .blocked(H2)
        .cap()
        .restored();
    // The same close after Doctor's no-fix completion: no cap record at all.
    let ended_without_a_fix = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H1)
        .bot(&format!("<!-- loom:doctor-no-fix head={H1} -->\nnothing to fix"))
        .restored();
    for closed in [ended_at_the_cap, ended_without_a_fix] {
        assert!(routing_stands(&closed.records()), "the restoration answers its own episode");
        let next = closed.hold().blocked(H3).cap();
        assert_eq!(next.at(H3), CappedRouting::Route);
        assert!(!routing_stands(&next.records()));

        // Someone rewords the old receipt's prose afterwards: `updated_at`
        // now follows the new cap, and the body still reads `routing=restored`.
        let mut edited = next.clone();
        let old = edited
            .0
            .iter_mut()
            .find(|r| doctor_grant::restored_routing(r["body"].as_str().unwrap()))
            .unwrap();
        old["body"] = format!("{}\nreworded", old["body"].as_str().unwrap()).into();
        old["updated_at"] = "2026-12-21T00:00:00Z".into();
        assert!(doctor_grant::restored_routing(old["body"].as_str().unwrap()));
        assert_eq!(edited.at(H3), CappedRouting::Route, "the edit answers nothing new");
        assert!(!routing_stands(&edited.records()));
        assert_eq!(classified(&edited), (true, "stray-operator"));

        // The new episode's own recommendation is what settles it.
        assert_eq!(edited.recommendation().at(H3), CappedRouting::Routed);
    }
}

/// A consumed grant at `H1` whose cycle submitted `H2`, a fresh hold notice on
/// `H2`, the blocking review there, its cap record and the close's restoration,
/// with `extra` posted between the receipt and the notice.
fn closed_on_h2(extra: impl FnOnce(Thread) -> Thread) -> Thread {
    extra(
        Thread::default()
            .hold()
            .cap()
            .recommendation()
            .cycle(H1, true, H2),
    )
    .hold()
    .blocked(H2)
    .cap()
    .restored()
}

/// #17858: the blocking review on `H2` posted as the ee App's formal review.
/// Comments alone place the cycle's end at the receipt, so the later hold
/// notice makes the restored label look stray; the effective history does not.
#[test]
fn an_app_rejection_ends_the_cycle_in_the_spliced_history() {
    use crate::role_runner::ratification_lane::{AppReviews, Review, ReviewApps};
    let mut thread = closed_on_h2(|t| t);
    let verdict = format!("sha={H2} verdict=changes-requested");
    let at = thread
        .0
        .iter()
        .position(|r| r["body"].as_str().unwrap().contains(&verdict))
        .unwrap();
    let submitted = thread.0.remove(at)["created_at"].clone();
    assert_eq!(classified(&thread), (true, "stray-operator"));

    let apps = ReviewApps::from_effective(&serde_json::json!({"ratificationLane": {"reviewApps":
        {"counts": "either", "ee": {"endpoint": "https://ee.example.internal/r", "accountId": 1}}}}))
    .unwrap();
    let review = Review::from_record(&serde_json::json!({
        "id": 1,
        "user": {"login": "ratify-ee[bot]", "id": 1, "type": "Bot"},
        "body": format!(
            "<!-- RATIFY-KEY: ee verdict=request-changes block={BLOCK} sha={H2} \
             reviewer=ratification-ee date=2026-12-20T00:00:00Z -->\nreview"
        ),
        "state": "CHANGES_REQUESTED",
        "commit_id": H2,
        "submitted_at": submitted,
        "html_url": "https://example/o/r/pull/7#pullrequestreview-1",
    }))
    .unwrap();
    let app = AppReviews {
        apps,
        reviews: vec![review],
    };
    let effective = Thread(app.verdict_records(&thread.0, BLOCK));
    assert!(routing_stands(&effective.records()));
    assert_eq!(classified(&effective), (false, "champion-hold"));
}

#[test]
fn a_verdict_on_another_head_does_not_end_the_cycle() {
    // The review of `295ea7cc3`: a late rejection of the granted head is not
    // the review of what the cycle submitted.
    for closed in [
        closed_on_h2(|t| t),
        closed_on_h2(|t| t.blocked(H1)),
        closed_on_h2(|t| t.blocked(H1).cap()),
    ] {
        assert_eq!(closed.at(H2), CappedRouting::Routed);
        assert!(routing_stands(&closed.records()));
        assert_eq!(classified(&closed), (false, "champion-hold"));
    }
}

#[test]
fn a_cancelled_launch_restores_its_own_episode_only() {
    // Both restored shapes of a refused launch: the rewritten `cancelled`
    // receipt, and a consumption receipt carrying the refusal.
    let launched = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H1)
        .restored();
    let receipt = launched
        .0
        .iter()
        .position(|r| doctor_grant::restored_routing(r["body"].as_str().unwrap()))
        .unwrap();
    let body = launched.bodies()[receipt].replace(&format!(" result={H1}"), "");
    let grant = doctor_grant::parse_consumed(&body).unwrap().2;
    let cancelled = format!(
        "{}grant={grant} routing=restored -->\nDoctor did not launch.",
        doctor_grant::CANCELLED
    );
    let pending = body.replacen(" -->", &format!(" {} -->", doctor_grant::CANCEL_PENDING), 1);
    let proof = doctor_grant::cancellation_proof(grant, 1);
    for (receipt_body, extra) in [(cancelled, None), (pending, None), (body, Some(proof))] {
        let mut closed = launched.clone();
        closed.0[receipt]["body"] = receipt_body.into();
        if let Some(proof) = extra {
            closed = closed.bot(&proof);
        }
        assert!(routing_stands(&closed.records()), "the restoration answers its own episode");
        // The head has moved on, so the returned grant no longer stands. A
        // later rejection of `H1` is still not this launch's review.
        let mut next = closed.hold().blocked(H1).cap();
        assert_eq!(next.at(H3), CappedRouting::Route);
        // Rewording the old receipt moves `updated_at` past the new cap.
        next.0[receipt]["updated_at"] = "2026-12-21T00:00:00Z".into();
        assert_eq!(next.at(H3), CappedRouting::Route, "the edit answers nothing new");
        assert!(!routing_stands(&next.records()));
    }
}

/// The classifier's two questions on a thread whose `loom:operator` the fleet
/// App applied: is the label stray, and what `champion-hold classify` prints.
fn classified(thread: &Thread) -> (bool, &'static str) {
    use crate::champion_hold::classify::{
        classify_operator, stray_operator_candidate, OperatorAdder,
    };
    let inbox = ["loom:blocked", "loom:changes-requested", "loom:operator"];
    let records = thread.records();
    (
        stray_operator_candidate(&inbox, &records),
        classify_operator(&inbox, &records, Some(OperatorAdder::Fleet)).state(),
    )
}

#[test]
fn the_classifier_reads_a_restored_label_as_the_routing() {
    // A recommendation, a grant that took the label off, the fresh hold
    // notice on the head the cycle produced, the cap, and the close's
    // restoration. No recommendation follows the newest hold notice.
    let closing = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .hold()
        .blocked(H2)
        .cap();
    assert!(!routing_stands(&closing.records()), "the close has not run");
    let closed = closing.restored();

    // One fixture, every reader: the routing reader, the classifier's stray
    // test and the rule the hold migration calls agree the label is owed.
    assert_eq!(closed.at(H2), CappedRouting::Routed);
    assert!(routing_stands(&closed.records()));
    assert_eq!(classified(&closed), (false, "champion-hold"));

    // The label went back before the cap record landed.
    let early = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .hold()
        .blocked(H2)
        .restored();
    assert!(routing_stands(&early.records()));

    // A receipt that kept the routing restored nothing.
    assert!(!routing_stands(&pr_17475().records()));
    assert_eq!(classified(&pr_17475()), (true, "stray-operator"));
}

#[test]
fn only_a_current_routing_settles_a_label_after_a_fresh_hold() {
    // A completed, restored cycle, then a fresh hold notice: a new episode.
    // A fleet-applied `loom:operator` on it answers to no routing.
    let closed = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .hold()
        .blocked(H2)
        .cap()
        .restored();
    let reheld = closed.hold();
    assert_eq!(classified(&reheld), (true, "stray-operator"));

    // The next blocking review and its cap record are no routing either: the
    // old restored receipt does not count again (the review of `be86a5cec`),
    // and neither does a label applied after that cap with no record of its
    // own, which is what a routing that stopped before its comment leaves.
    let capped = reheld.blocked(H3).cap();
    assert_eq!(classified(&capped), (true, "stray-operator"));
    assert_eq!(capped.at(H3), CappedRouting::Route, "the pass still owes this episode");
    assert_eq!(classified(&capped.clone().cap()), (true, "stray-operator"), "a doubled cap");

    // Only this episode's own routing settles it, for every reader at once.
    let routed = capped.recommendation();
    assert_eq!(classified(&routed), (false, "champion-hold"));
    assert_eq!(routed.at(H3), CappedRouting::Routed);

    // The same boundary after a grant the operator gave with the label off
    // (#17200): the first recommendation answers nothing after the receipt.
    assert_eq!(classified(&pr_17200()), (true, "stray-operator"));
    assert_eq!(classified(&pr_17200().recommendation()), (false, "champion-hold"));

    // Bodies alone carry no edit time, so a restoration is placed where its
    // receipt was posted: the cycle's own hold notice then reads as later.
    // The CLI and the live migration pass records for that reason.
    let closed = Thread::default()
        .hold()
        .cap()
        .recommendation()
        .cycle(H1, true, H2)
        .hold()
        .blocked(H2)
        .cap()
        .restored();
    assert!(routing_stands(&closed.records()));
    assert!(!routing_stands(&closed.bodies()));
}

#[test]
fn a_release_or_a_freeze_since_discovery_writes_nothing() {
    let thread = pr_17200();
    let live = |open: bool, labels: &[&str], thread: &Thread| {
        live_routing(open, labels, &thread.0, &thread.reading(), H2)
    };
    let parked = ["loom:blocked", "loom:changes-requested"];
    assert_eq!(live(true, &parked, &thread), CappedRouting::Route);

    assert_eq!(live(false, &parked, &thread), CappedRouting::Ineligible, "closed");
    for (labels, why) in [
        (vec!["loom:changes-requested"], "the hold was released"),
        (vec!["loom:blocked"], "the review was answered"),
        (vec!["loom:blocked", "loom:changes-requested", "loom:frozen"], "frozen"),
        (vec!["loom:blocked", "loom:changes-requested", "loom:operator"], "in the inbox"),
        (
            vec![
                "loom:blocked",
                "loom:changes-requested",
                "loom:operator-decision",
            ],
            "held",
        ),
    ] {
        assert_eq!(live(true, &labels, &thread), CappedRouting::Ineligible, "{why}");
    }

    // Not a Champion hold (a foreign park), and a hold Doctor works again.
    let foreign = Thread::default().cap();
    assert_eq!(live(true, &parked, &foreign), CappedRouting::Ineligible);
    let reheld = thread.clone().hold();
    assert_eq!(live(true, &parked, &reheld), CappedRouting::Ineligible, "no cap since the hold");
}
