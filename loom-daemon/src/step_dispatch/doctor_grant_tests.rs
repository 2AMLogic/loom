//! The cycle grant's consumption, close pass and ledger (#17447).

use super::*;
use crate::champion_hold::DOCTOR_CYCLE_CAP_MARKER;
use crate::work_finder::step_item::{RepoInput, TrustedComments};

#[path = "doctor_grant_export_tests.rs"]
mod export;

const CHANGES: &str = "loom:changes-requested";
const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";

fn policy() -> TrustPolicy {
    TrustPolicy::new(
        crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
        Some("loom-self[bot]".to_string()),
        Vec::new(),
    )
}

fn operator(id: u64, body: &str) -> Value {
    serde_json::json!({
        "id": id, "body": body,
        "user": {"login": "rjwalters", "type": "User"}, "author_association": "OWNER"
    })
}

fn bot(id: u64, body: &str) -> Value {
    serde_json::json!({
        "id": id, "body": body,
        "user": {"login": "loom-self[bot]", "type": "Bot"}, "author_association": "NONE"
    })
}

fn grant(id: u64, head: &str) -> Grant {
    Grant {
        head: head.into(),
        scope: "the bias relay only".into(),
        id,
        by: "rjwalters".into(),
        at: 1,
    }
}

fn grant_record(id: u64, head: &str) -> Value {
    operator(
        id,
        &format!("<!-- loom:doctor-cycle-grant head={head} -->\nthe bias relay only"),
    )
}

fn verdict(head: &str) -> Value {
    bot(90, &format!("<!-- loom:verdict-sha sha={head} verdict=changes-requested -->"))
}

/// An in-memory forge: the thread, the PR, and every write it received.
#[derive(Default)]
struct FakeForge {
    thread: Vec<Value>,
    head: Option<String>,
    labels: Vec<String>,
    writes: Vec<String>,
    fail_read: bool,
    body: String,
    decision_on_reservation: Option<String>,
    refusal_root: Option<PathBuf>,
    operator_event: Option<(String, chrono::DateTime<chrono::Utc>)>,
    linked: LinkedIssueLabels,
    /// A comment whose body starts with this is refused.
    fail_comment: Option<&'static str>,
    lose_receipt_response: bool,
    fail_remove: bool,
    fail_add: bool,
    fail_patch: bool,
    peer_doctor_lease: bool,
    timeline: Vec<Value>,
    /// `(comment id, body)` of every patch.
    patches: Vec<(u64, String)>,
}

impl FakeForge {
    fn capped(head: &str) -> Self {
        Self {
            thread: vec![
                bot(1, "<!-- champion:merge-risk-hold -->\nheld"),
                bot(2, "<!-- loom:doctor-cycle-cap -->\nparked"),
                {
                    let mut rec = bot(20, crate::champion_hold::CAPPED_HOLD_RECOMMENDATION_MARKER);
                    rec["created_at"] = "2026-12-01T00:01:00Z".into();
                    rec
                },
                grant_record(3, head),
            ],
            head: Some(head.into()),
            operator_event: Some((
                "loom-self[bot]".into(),
                "2026-12-01T00:00:00Z".parse().unwrap(),
            )),
            labels: vec![
                "loom:changes-requested".into(),
                "loom:blocked".into(),
                OPERATOR.into(),
            ],
            ..Self::default()
        }
    }
}

impl ConsumeForge for FakeForge {
    fn trusted_comments(&mut self, pr: u32) -> Option<Vec<Value>> {
        self.writes.push(format!("read:comments:{pr}"));
        (!self.fail_read).then(|| self.thread.clone())
    }

    fn live_pull(&mut self, pr: u32) -> Option<LivePull> {
        self.writes.push(format!("read:head:{pr}"));
        Some(LivePull {
            head: self.head.clone()?,
            labels: self.labels.clone(),
            body: self.body.clone(),
            base_ref: Some("main".into()),
            linked: self.linked.clone(),
            skips: vec![],
        })
    }

    fn refusal_root(&self) -> Option<&Path> {
        self.refusal_root.as_deref()
    }

    fn repo(&self) -> &str {
        "o/r"
    }
    fn thrash_heads(&self) -> usize {
        5
    }

    fn routed_since(&mut self, _: u32, receipt: u64) -> Result<bool, String> {
        routed_since_receipt(&self.timeline, receipt).ok_or("timeline unavailable".into())
    }
    fn operator_application(&mut self, _: u32) -> Option<(String, chrono::DateTime<chrono::Utc>)> {
        self.operator_event.clone()
    }

    fn comment(&mut self, pr: u32, body: &str) -> Result<u64, String> {
        self.writes.push(format!("comment:{body}"));
        if self
            .fail_comment
            .is_some_and(|prefix| body.starts_with(prefix))
        {
            return Err(format!("403 on PR #{pr}"));
        }
        let id = self
            .thread
            .iter()
            .filter_map(|r| r["id"].as_u64())
            .max()
            .unwrap_or(50)
            + 1;
        self.thread.push(bot(id, body));
        if body.starts_with(doctor_grant::CONSUMED_PREFIX) {
            if let Some(decision) = self.decision_on_reservation.take() {
                self.body = decision;
            }
        }
        self.timeline
            .push(serde_json::json!({"event": "commented", "id": id}));
        if self.lose_receipt_response && body.starts_with(doctor_grant::CONSUMED_PREFIX) {
            self.lose_receipt_response = false;
            return Err("connection closed after saving the receipt".into());
        }
        Ok(id)
    }

    fn patch(&mut self, id: u64, body: &str) -> Result<(), String> {
        if self.fail_patch
            && (body.contains(doctor_grant::CANCEL_PENDING)
                || body.starts_with(doctor_grant::CANCELLED))
        {
            return Err("receipt patch failed".into());
        }
        let record = self
            .thread
            .iter_mut()
            .find(|r| r["id"] == id)
            .ok_or("missing receipt")?;
        record["body"] = body.into();
        record["updated_at"] = "2026-12-02T00:00:00Z".into();
        Ok(())
    }

    fn remove_label(&mut self, pr: u32, label: &str) -> Result<(), String> {
        self.writes.push(format!("remove:{pr}:{label}"));
        if self.fail_remove {
            return Err("500".into());
        }
        self.labels.retain(|l| l != label);
        Ok(())
    }

    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String> {
        self.writes.push(format!("add:{pr}:{label}"));
        if self.fail_add {
            return Err("500".into());
        }
        if !has(&self.labels, label) {
            self.labels.push(label.to_string());
            self.timeline
                .push(serde_json::json!({"event": "labeled", "label": {"name":label}}));
        }
        Ok(())
    }
}

impl CloseForge for FakeForge {
    fn with_current(
        &mut self,
        pr: u32,
        planned: &Due,
        write: impl FnOnce(&mut Self, &Due) -> bool,
    ) -> bool {
        assert_eq!(pr, 21);
        if self.peer_doctor_lease {
            return false;
        }
        let Some(head) = &self.head else {
            return write(self, planned);
        };
        let fresh = current_due(
            &self.labels,
            &markers(self.thread.clone(), head),
            head,
            self.refusal_root.as_deref(),
            pr,
        )
        .and_then(|live| still_due(planned, live));
        fresh.is_some_and(|current| write(self, &current))
    }

    fn refusal_root(&self) -> Option<&Path> {
        self.refusal_root.as_deref()
    }

    fn routed_since(&mut self, pr: u32, receipt: u64) -> Result<bool, String> {
        ConsumeForge::routed_since(self, pr, receipt)
    }

    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String> {
        self.writes.push(format!("close:{pr}"));
        ConsumeForge::comment(self, pr, body).map(|_| ())
    }

    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String> {
        ConsumeForge::add_label(self, pr, label)
    }

    fn patch(&mut self, comment: u64, body: &str) -> Result<(), String> {
        self.patches.push((comment, body.to_string()));
        if self.fail_patch {
            return Err("receipt patch failed".into());
        }
        ConsumeForge::patch(self, comment, body)
    }
}

fn refusal(reason: &str, e: StepRefusal) -> StepRefusal {
    assert_eq!(e.reason, reason, "{e}");
    assert!(crate::fleet_dispatch::proto::REFUSE_REASONS.contains(&e.reason));
    e
}

#[test]
fn a_current_grant_is_consumed_once_under_the_lease_with_the_routing_off() {
    let p = policy();
    let mut forge = FakeForge::capped(H1);
    let g = grant(3, H1);
    assert!(
        consume_with(&mut forge, 21, &g, &p, "step-doctor-21-1")
            .unwrap()
            .restore_routing
    );
    assert_eq!(forge.writes[3], "read:head:21");
    assert_eq!(forge.writes[4], "remove:21:loom:operator");
    let posted = &forge.writes[2];
    assert!(
        posted.starts_with("comment:<!-- loom:doctor-cycle-grant consumed head=1111"),
        "{posted}"
    );
    assert!(posted.contains("routing=removed grant=3 -->"), "{posted}");
    assert!(!forge.labels.contains(&OPERATOR.to_string()));

    // A competing dispatch after a restart: the record is on the thread, so
    // the grant reads as spent and nothing more is written.
    let writes = forge.writes.len();
    let e = consume_with(&mut forge, 21, &g, &p, "step-doctor-21-1").unwrap_err();
    refusal(REASON_CONSUMED, e);
    assert_eq!(forge.writes.len(), writes + 1, "one read, no write");
    assert_eq!(forge.labels, vec!["loom:changes-requested", "loom:blocked"]);

    // The PR without the routing label: nothing to take off, `kept`.
    let mut plain = FakeForge::capped(H1);
    plain.labels.pop();
    assert!(
        !consume_with(&mut plain, 21, &g, &p, "step-doctor-21-1")
            .unwrap()
            .restore_routing
    );
    assert!(plain.writes[2].contains("routing=kept grant=3"), "{:?}", plain.writes);
}

/// #17475 after the Capped-PR Recovery Pass routed its second cap episode
/// (#17616): the first grant kept the routing, a fresh hold notice and two
/// cap records followed, and the pass added `loom:operator` and posted a
/// second recommendation. `rerouted: false` leaves that recommendation out.
fn capped_again(rerouted: bool) -> FakeForge {
    let stamped = |mut record: Value, at: &str| {
        record["created_at"] = at.into();
        record
    };
    let rec = crate::champion_hold::CAPPED_HOLD_RECOMMENDATION_MARKER;
    let first = doctor_grant::handback_body(&consumed_body(&grant(21, H1), false), 21, H2).unwrap();
    let mut thread = vec![
        bot(1, "<!-- champion:merge-risk-hold -->\nheld"),
        bot(2, "<!-- loom:doctor-cycle-cap -->\nparked"),
        stamped(bot(20, rec), "2026-12-20T20:29:10Z"),
        grant_record(21, H1),
        bot(22, &first),
        bot(23, "<!-- champion:merge-risk-hold -->\nheld at the new head"),
        bot(24, &format!("<!-- loom:verdict-sha sha={H2} verdict=changes-requested -->")),
        bot(25, "<!-- loom:doctor-cycle-cap -->\nparked"),
        bot(26, "<!-- loom:doctor-cycle-cap -->\nparked"),
    ];
    if rerouted {
        thread.push(stamped(bot(27, rec), "2026-12-22T16:00:01Z"));
    }
    thread.push(grant_record(28, H2));
    FakeForge {
        thread,
        head: Some(H2.into()),
        // The pass labels first, then posts the recommendation.
        operator_event: Some(("loom-self[bot]".into(), "2026-12-22T16:00:00Z".parse().unwrap())),
        labels: vec![
            "loom:changes-requested".into(),
            "loom:blocked".into(),
            OPERATOR.into(),
        ],
        ..FakeForge::default()
    }
}

#[test]
fn a_grant_after_the_second_routing_is_consumed_with_the_routing_off() {
    let p = policy();
    let g = grant(28, H2);
    let mut forge = capped_again(true);
    let applied = forge.operator_event.clone().unwrap();
    assert!(owns_routing(&forge.thread, &applied), "the new recommendation owns the label");
    let receipt = consume_with(&mut forge, 21, &g, &p, "step-doctor-21-2").unwrap();
    assert!(receipt.restore_routing, "the close restores what this consumption takes off");
    assert!(receipt.body.contains("routing=removed grant=28"), "{}", receipt.body);
    assert_eq!(forge.labels, vec!["loom:changes-requested", "loom:blocked"]);

    // Without it nothing vouches for the label: the first recommendation
    // predates both the fresh hold notice and this application.
    let mut unrouted = capped_again(false);
    assert!(!owns_routing(&unrouted.thread, &applied));
    refusal(
        REASON_ROUTING,
        consume_with(&mut unrouted, 21, &g, &p, "step-doctor-21-2").unwrap_err(),
    );
    assert!(unrouted.labels.contains(&OPERATOR.to_string()));
}

#[test]
fn every_refusal_leaves_the_grant_unspent() {
    let p = policy();
    let g = grant(3, H1);

    // A stale head: a push landed between the draw and the spawn.
    let mut stale = FakeForge::capped(H1);
    stale.head = Some(H2.into());
    refusal(
        REASON_STALE,
        consume_with(&mut stale, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );
    assert!(!stale
        .writes
        .iter()
        .any(|w| w.starts_with("remove") || w.starts_with("comment:")));
    assert_eq!(stale.labels.len(), 3);

    // An unreadable thread, and an unreadable PR.
    let mut unreadable = FakeForge::capped(H1);
    unreadable.fail_read = true;
    refusal(
        REASON_UNVERIFIED,
        consume_with(&mut unreadable, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );
    let mut closed = FakeForge::capped(H1);
    closed.head = None;
    refusal(
        REASON_UNVERIFIED,
        consume_with(&mut closed, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );
    assert_eq!(closed.writes, ["read:comments:21", "read:head:21"]);

    // A newer grant stands: this step drew under a superseded one.
    let mut superseded = FakeForge::capped(H1);
    superseded.thread.push(grant_record(4, H1));
    refusal(
        REASON_GONE,
        consume_with(&mut superseded, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );

    // An operator's grant whose author lost authority reads as no grant.
    let mut revoked = FakeForge::capped(H1);
    revoked.thread[3]["author_association"] = serde_json::json!("NONE");
    refusal(
        REASON_GONE,
        consume_with(&mut revoked, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );

    // The label write failed: the reservation is cancelled under the lease.
    let mut stuck = FakeForge::capped(H1);
    stuck.fail_remove = true;
    refusal(
        REASON_ROUTING,
        consume_with(&mut stuck, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );
    assert!(doctor_grant::read(&stuck.thread, &p, "o/r#21")
        .standing
        .is_some());

    let mut failed = FakeForge::capped(H1);
    failed.fail_comment = Some("<!-- loom:doctor-cycle-grant consumed");
    refusal(
        REASON_UNVERIFIED,
        consume_with(&mut failed, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );
    assert!(!failed.writes.iter().any(|w| w.starts_with("remove:")));
    assert_eq!(failed.labels.len(), 3);
}

fn thread_after_pass(blocked: bool, cap_record: bool) -> Vec<Value> {
    let mut thread = vec![
        bot(1, "<!-- champion:merge-risk-hold -->\nheld"),
        grant_record(2, H1),
        bot(3, &format!("<!-- loom:doctor-cycle-grant consumed head={H1} routing=removed grant=2 result={H2} -->\nspent")),
    ];
    if blocked {
        thread.push(verdict(H2));
    }
    if cap_record {
        thread.push(bot(4, "<!-- loom:doctor-cycle-cap -->\nParked"));
    }
    thread
}

/// The markers of `thread`, bound to the PR's head as the gather assembles
/// them.
fn markers(thread: Vec<Value>, head: &str) -> PullMarkers {
    let p = policy();
    let trusted = TrustedComments::filtered(&p, thread);
    let mut m = PullMarkers::from_trusted_bounded(&trusted, "o/r", 21, 5)
        .with_cycle_grant(&trusted, &p, "o/r#21");
    m.bind_cycle_grant(Some(head));
    m
}

fn due(
    rows: &[RestIssue],
    markers: &HashMap<u32, PullMarkers>,
    heads: &HashMap<u32, String>,
) -> Vec<(u32, Due)> {
    super::due(rows, markers, heads, None)
}

fn row(pr: u32, labels: &[&str]) -> RestIssue {
    RestIssue {
        number: pr,
        title: Some(format!("row {pr}")),
        labels: labels.iter().map(ToString::to_string).collect(),
        created_at: None,
        updated_at: None,
        closed_at: None,
        state: "open".into(),
        body: None,
        author: Some("bot".into()),
        author_association: None,
        is_pull_request: true,
        comments: Some(0),
        open_sub_issues: None,
        labels_at: None,
        draft: false,
    }
}

#[test]
fn a_blocking_review_of_the_produced_head_closes_the_cycle_with_a_cap_record() {
    let heads = HashMap::from([(21, H2.to_string())]);
    let parked = row(21, &["loom:changes-requested", "loom:blocked"]);

    // Blocked at H2, no cap record after the verdict: the record is owed,
    // and the routing the consumption took off with it.
    let m = markers(thread_after_pass(true, false), H2);
    assert!(m.grant_cycle.as_ref().is_some_and(|c| c.routing_removed));
    let owed = due(std::slice::from_ref(&parked), &HashMap::from([(21, m)]), &heads);
    assert_eq!(owed.len(), 1);
    assert!(owed[0].1.close && owed[0].1.route, "{owed:?}");

    // The thrash pass is recording its own cap this tick: no second record,
    // but the routing is still owed.
    let mut thrash = markers(thread_after_pass(true, false), H2);
    thrash.thrash_record_due = Some(crate::champion_hold::review_thrash::Thrash {
        heads: Vec::new(),
        completed_at: 3,
    });
    let owed = due(std::slice::from_ref(&parked), &HashMap::from([(21, thrash)]), &heads);
    assert!(!owed[0].1.close && owed[0].1.route, "{owed:?}");

    // After the record stands, only the routing is owed, until the human
    // has the label back.
    let m = markers(thread_after_pass(true, true), H2);
    let owed = due(std::slice::from_ref(&parked), &HashMap::from([(21, m)]), &heads);
    assert!(!owed[0].1.close && owed[0].1.route, "{owed:?}");
    let routed = row(21, &["loom:changes-requested", "loom:blocked", OPERATOR]);
    let owed = due(
        &[routed],
        &HashMap::from([(21, markers(thread_after_pass(true, true), H2))]),
        &heads,
    );
    assert!(owed[0].1.route, "a present label still needs receipt acknowledgement");
    // A Doctor still working (its claim on) is never re-routed mid-pass.
    let treating = row(21, &["loom:changes-requested", "loom:blocked", "loom:treating"]);
    assert!(due(
        &[treating],
        &HashMap::from([(21, markers(thread_after_pass(true, true), H2))]),
        &heads
    )
    .is_empty());
    // Nor a PR on its way to Judge, nor one whose head the listing cannot vouch for.
    let reviewing = row(21, &["loom:review-requested", "loom:blocked"]);
    assert!(due(
        &[reviewing],
        &HashMap::from([(21, markers(thread_after_pass(true, true), H2))]),
        &heads
    )
    .is_empty());
    let unknown = HashMap::new();
    assert!(due(
        std::slice::from_ref(&parked),
        &HashMap::from([(21, markers(thread_after_pass(true, true), H2))]),
        &unknown
    )
    .is_empty());

    // Approved, or nobody has reviewed the produced head yet: nothing is owed.
    let m = markers(thread_after_pass(false, false), H2);
    assert!(due(std::slice::from_ref(&parked), &HashMap::from([(21, m)]), &heads).is_empty());
    // Doctor pushed nothing and the old verdict stands: no second record,
    // but the cycle ended blocked, so the routing is owed.
    let same = vec![
        bot(1, "<!-- champion:merge-risk-hold -->\nheld"),
        grant_record(2, H1),
        bot(
            3,
            "<!-- loom:doctor-cycle-grant consumed head=111111111111 routing=removed grant=2 -->",
        ),
        verdict(H1),
    ];
    let owed = due(
        &[parked],
        &HashMap::from([(21, markers(same, H1))]),
        &HashMap::from([(21, H1.to_string())]),
    );
    assert!(!owed[0].1.close && owed[0].1.route, "{owed:?}");
}

#[test]
fn the_close_posts_the_record_then_the_routing_then_marks_the_record() {
    let mut forge = FakeForge {
        thread: thread_after_pass(true, false),
        timeline: vec![serde_json::json!({"event":"commented", "id":3})],
        ..FakeForge::default()
    };
    let cycle = markers(thread_after_pass(true, false), H2)
        .grant_cycle
        .unwrap();
    let d = vec![(
        21,
        Due {
            close: true,
            route: true,
            cycle: cycle.clone(),
            head: H2.into(),
        },
    )];
    assert_eq!(apply(Some(&mut forge), &d), vec![21]);
    assert_eq!(forge.writes[0], "close:21");
    let cap = &forge.writes[1];
    assert!(cap.starts_with(&format!("comment:{DOCTOR_CYCLE_CAP_MARKER}")), "{cap}");
    assert!(cap.contains("#17447"), "{cap}");
    assert_eq!(forge.writes[2], "add:21:loom:operator");
    assert_eq!(forge.patches.len(), 1);
    assert_eq!(forge.patches[0].0, cycle.comment);
    assert!(forge.patches[0].1.starts_with(&format!(
        "<!-- loom:doctor-cycle-grant consumed head={H1} routing=restored grant=2 result={H2} -->"
    )));
    // The marked record reads as restored: the routing is no longer owed.
    let mut thread = thread_after_pass(true, false);
    thread[2]["body"] = serde_json::json!(forge.patches[0].1);
    assert!(!markers(thread, H2).grant_cycle.unwrap().routing_removed);

    // A failed record: no routing, no patch; the next tick retries both.
    let mut failed = FakeForge {
        fail_comment: Some(DOCTOR_CYCLE_CAP_MARKER),
        ..FakeForge::default()
    };
    assert!(apply(Some(&mut failed), &d).is_empty());
    assert_eq!(failed.writes.len(), 2, "the record was attempted, the label and patch were not");
    assert!(failed.writes[1].starts_with(&format!("comment:{DOCTOR_CYCLE_CAP_MARKER}")));
    assert!(failed.patches.is_empty());
    // No writer: nothing is written.
    let none = FakeForge::default();
    assert!(apply(None::<&mut FakeForge>, &d).is_empty());
    assert!(none.writes.is_empty());
}

#[test]
fn a_failed_receipt_patch_retries_without_reopening_a_cleared_inbox() {
    let heads = HashMap::from([(21, H2.to_string())]);
    for human_cleared in [false, true] {
        let mut forge = FakeForge {
            thread: thread_after_pass(true, true),
            labels: vec![CHANGES.into(), "loom:blocked".into()],
            // The original application predates the receipt; only a later one counts.
            timeline: vec![
                serde_json::json!({"event":"labeled","label":{"name":OPERATOR}}),
                serde_json::json!({"event":"commented","id":3}),
                serde_json::json!({"event":"unlabeled","label":{"name":OPERATOR}}),
            ],
            fail_patch: true,
            ..FakeForge::default()
        };
        let owed = |f: &FakeForge| {
            let labels: Vec<_> = f.labels.iter().map(String::as_str).collect();
            due(
                &[row(21, &labels)],
                &HashMap::from([(21, markers(f.thread.clone(), H2))]),
                &heads,
            )
        };
        let first = owed(&forge);
        apply(Some(&mut forge), &first);
        assert!(has(&forge.labels, OPERATOR));
        if human_cleared {
            ConsumeForge::remove_label(&mut forge, 21, OPERATOR).unwrap();
            forge
                .timeline
                .push(serde_json::json!({"event":"unlabeled","label":{"name":OPERATOR}}));
        }
        forge.fail_patch = false;
        let retry = owed(&forge);
        apply(Some(&mut forge), &retry);
        assert_eq!(forge.patches.len(), 2);
        assert_eq!(
            forge
                .writes
                .iter()
                .filter(|w| w.starts_with("add:"))
                .count(),
            1
        );
        assert_eq!(has(&forge.labels, OPERATOR), !human_cleared);
        assert!(owed(&forge).is_empty());
    }
}

#[test]
fn expiration_needs_a_superseding_grant_or_a_verified_changed_head() {
    let slug = "grant-transitions/supersession";
    let policy = policy();
    let records = |ids: &[u64]| {
        let t = TrustedComments::filtered(
            &policy,
            ids.iter().map(|&id| grant_record(id, H1)).collect(),
        );
        PullMarkers::from_trusted(&t, slug, 21).with_cycle_grant(&t, &policy, &format!("{slug}#21"))
    };
    let seen = |id| {
        *ledger()
            .lock()
            .unwrap()
            .emitted
            .get(&(slug.into(), 21, id))
            .unwrap_or(&0)
    };
    let first = records(&[3]);
    observe(slug, 21, &first, None);
    assert_eq!(seen(3), 0);
    observe(slug, 21, &first, Some(H1));
    assert_eq!(seen(3), ISSUED);
    let next = records(&[3, 4]);
    for _ in 0..2 {
        observe(slug, 21, &next, Some(H1));
        assert_eq!(seen(3), ISSUED | EXPIRED);
        assert_eq!(seen(4), ISSUED);
    }
    // A stale cached listing cannot expire the standing grant.
    let markers = HashMap::from([(21, next.clone())]);
    let inputs = Inputs {
        repo: RepoInput {
            slug: slug.into(),
            ..RepoInput::default()
        },
        ..Inputs::default()
    };
    tick(
        &inputs,
        Path::new("."),
        Path::new("gh"),
        &[],
        &markers,
        &HashMap::from([(21, H2.into())]),
        true,
    );
    observe(slug, 21, &next, None);
    observe(slug, 21, &next, Some(H1));
    assert_eq!(seen(4), ISSUED);
    observe(slug, 21, &next, Some(H2));
    assert_eq!(seen(4), ISSUED | EXPIRED);
}

#[test]
fn a_transition_is_emitted_once_per_process_and_a_close_once_per_record() {
    let mut m = markers(thread_after_pass(false, false), H2);
    let g = Grant {
        head: H2.into(),
        scope: "x".into(),
        id: 77,
        by: "rjwalters".into(),
        at: 0,
    };
    m.cycle_grant = Some(g.clone());
    // Repeated ticks: the first claims, the rest do not.
    assert!(claim("emit-once/o", 21, 77, ISSUED));
    assert!(!claim("emit-once/o", 21, 77, ISSUED));
    assert!(claim("emit-once/o", 21, 77, EXPIRED));
    assert!(!claim("emit-once/o", 21, 77, EXPIRED));
    assert!(claim("emit-once/o", 21, 77, CONSUMED));
    assert!(!claim("emit-once/o", 21, 77, CONSUMED));
    // Another grant on the same PR is its own lifecycle.
    assert!(claim("emit-once/o", 21, 78, ISSUED));

    let cycle = markers(thread_after_pass(true, false), H2)
        .grant_cycle
        .unwrap();
    let d = |grant: u64, route| Due {
        close: true,
        route,
        head: H2.into(),
        cycle: Consumed {
            grant,
            ..cycle.clone()
        },
    };
    let mut ledger = Ledger::default();
    assert_eq!(unposted("close-once/o", vec![(21, d(3, true))], &mut ledger).len(), 1);
    ledger.closed.insert(("close-once/o".into(), 21), 3);
    // Inside the read-after-write lag the same close is not posted twice;
    // its routing still is, and a close with no routing waits for nothing.
    let left = unposted("close-once/o", vec![(21, d(3, true))], &mut ledger);
    assert!(!left[0].1.close && left[0].1.route);
    assert!(unposted("close-once/o", vec![(21, d(3, false))], &mut ledger).is_empty());
    // A later consumption on the same PR closes on its own record.
    assert!(
        unposted("close-once/o", vec![(21, d(9, false))], &mut ledger)[0]
            .1
            .close
    );
}

#[test]
fn a_granted_doctor_step_s_prompt_carries_the_flag_and_the_scope() {
    use crate::step_role::StepRole;
    use crate::sweep_registry::step_spawn::step_prompt;
    let g = Grant {
        head: H1.into(),
        scope: "Fix only the ee key's finding\non the bias relay.".into(),
        id: 3,
        by: "rjwalters".into(),
        at: 0,
    };
    let prompt = step_prompt(21, StepRole::Doctor, Some(&g));
    let mut lines = prompt.lines();
    assert_eq!(lines.next(), Some("/loom:doctor 21 --cycle-grant"));
    assert!(prompt.contains(&format!("from rjwalters at {H1}")));
    assert!(prompt.contains("--cycle-grant-id 3"));
    assert!(prompt.ends_with(&g.scope));
    let bare = step_prompt(
        21,
        StepRole::Doctor,
        Some(&Grant {
            scope: String::new(),
            ..g
        }),
    );
    assert!(bare.contains("named no"), "{bare}");
    assert_eq!(
        step_prompt(21, StepRole::Doctor, None),
        "/loom:doctor 21",
        "an ordinary step is unchanged"
    );
}

#[test]
fn a_prelaunch_refusal_restores_the_grant_but_a_started_child_spends_it() {
    let p = policy();
    let g = grant(3, H1);
    let mut forge = FakeForge::capped(H1);
    for reason in ["roll_paused", "spawn_failed"] {
        let refused = launch_with(&mut forge, 21, &g, &p, "step-doctor-21-1", || {
            Err::<(), _>(StepRefusal::new(reason, "no child"))
        })
        .unwrap_err();
        assert_eq!(refused.reason, reason);
        assert!(has(&forge.labels, OPERATOR));
        assert_eq!(
            doctor_grant::read(&forge.thread, &p, "o/r#21")
                .standing
                .unwrap()
                .id,
            g.id
        );
    }
    launch_with(&mut forge, 21, &g, &p, "step-doctor-21-1", || Ok(())).unwrap();
    assert!(!has(&forge.labels, OPERATOR));
    assert_eq!(
        launch_with(&mut forge, 21, &g, &p, "step-doctor-21-1", || -> Result<(), _> {
            panic!("second child")
        })
        .unwrap_err()
        .reason,
        REASON_CONSUMED
    );
}

fn current_work(forge: &FakeForge) -> Vec<(u32, Due)> {
    let head = forge.head.as_deref().unwrap();
    let labels: Vec<_> = forge.labels.iter().map(String::as_str).collect();
    super::due(
        &[row(21, &labels)],
        &HashMap::from([(21, markers(forge.thread.clone(), head))]),
        &HashMap::from([(21, head.to_owned())]),
        forge.refusal_root.as_deref(),
    )
}

#[test]
fn a_lost_receipt_response_is_recovered_before_another_launch() {
    let mut forge = FakeForge::capped(H1);
    let g = grant(3, H1);
    forge.lose_receipt_response = true;
    let fail = launch_with(&mut forge, 21, &g, &policy(), "first", || -> Result<(), _> {
        panic!("an unacknowledged reservation cannot launch")
    })
    .unwrap_err();
    assert_eq!(fail.reason, REASON_UNVERIFIED);
    assert!(has(&forge.labels, OPERATOR));
    let owed = current_work(&forge);
    assert_eq!(owed.len(), 1);
    assert!(owed[0].1.cycle.cancel_pending);
    // A stale gather cannot cancel the next dispatch's receipt.
    apply(Some(&mut forge), &owed);
    let (_, active) = launch_with(&mut forge, 21, &g, &policy(), "retry", || Ok(())).unwrap();
    apply(Some(&mut forge), &owed);
    let spent = doctor_grant::read(&forge.thread, &policy(), "o/r#21")
        .consumed
        .unwrap();
    assert_eq!(spent.comment, active.comment);
    assert!(!spent.cancel_pending);
    assert!(current_work(&forge).is_empty());
}

#[test]
fn a_failed_cancellation_write_leaves_recoverable_proof_on_the_thread() {
    let p = policy();
    let g = grant(3, H1);
    for fail_patch in [false, true] {
        let mut forge = FakeForge::capped(H1);
        forge.fail_add = !fail_patch;
        forge.fail_patch = fail_patch;
        let _ = launch_with(&mut forge, 21, &g, &p, "step-doctor-21-1", || {
            Err::<(), _>(StepRefusal::new("roll_paused", "no child"))
        })
        .unwrap_err();
        assert!(!has(&forge.labels, OPERATOR));
        let read = doctor_grant::read(&forge.thread, &p, "o/r#21");
        assert!(read.standing.is_none());
        assert!(read.consumed.unwrap().cancel_pending);
        refusal(
            REASON_CONSUMED,
            consume_with(&mut forge, 21, &g, &p, "step-doctor-21-2").unwrap_err(),
        );

        forge.fail_add = false;
        forge.fail_patch = false;
        let owed = current_work(&forge);
        apply(Some(&mut forge), &owed);
        assert!(has(&forge.labels, OPERATOR));
        assert!(current_work(&forge).is_empty());
        assert_eq!(
            doctor_grant::read(&forge.thread, &p, "o/r#21")
                .standing
                .unwrap()
                .id,
            g.id
        );
        assert!(consume_with(&mut forge, 21, &g, &p, "step-doctor-21-3").is_ok());
    }
}

#[test]
fn a_forge_outage_preserves_a_confirmed_refusal_for_gather() {
    let dir = tempfile::tempdir().unwrap();
    let p = policy();
    let g = grant(3, H1);
    let mut forge = FakeForge::capped(H1);
    forge.refusal_root = Some(dir.path().to_owned());
    forge.fail_patch = true;
    forge.fail_comment = Some("<!-- loom:doctor-grant-launch-refused");
    launch_with(&mut forge, 21, &g, &p, "step-doctor-21-1", || {
        Err::<(), _>(StepRefusal::new("roll_paused", "no child"))
    })
    .unwrap_err();

    assert!(!has(&forge.labels, OPERATOR));
    let cycle = doctor_grant::read(&forge.thread, &p, "o/r#21")
        .consumed
        .unwrap();
    assert!(!cycle.cancel_pending, "the forge recorded no cancellation");
    let journal = refusal_path(Some(dir.path()), 21, g.id, cycle.comment).unwrap();
    assert!(journal.is_file());
    let owed = current_work(&forge);
    assert_eq!(owed.len(), 1);
    assert!(owed[0].1.cycle.cancel_pending);
    assert!(owed[0].1.route);
    assert!(!owed[0].1.close);

    forge.fail_patch = false;
    forge.fail_comment = None;
    apply(Some(&mut forge), &owed);
    assert!(has(&forge.labels, OPERATOR));
    assert!(!journal.exists());
    assert!(current_work(&forge).is_empty());
    assert_eq!(
        doctor_grant::read(&forge.thread, &p, "o/r#21")
            .standing
            .unwrap()
            .id,
        g.id
    );
    assert!(consume_with(&mut forge, 21, &g, &p, "step-doctor-21-2").is_ok());
}

#[test]
fn market_escalation_restores_the_inbox_on_a_judge_approved_head() {
    let mut forge = FakeForge {
        thread: thread_after_pass(false, false),
        head: Some(H2.into()),
        labels: vec!["loom:pr".into(), "loom:blocked".into()],
        timeline: vec![serde_json::json!({"event": "commented", "id": 3})],
        ..FakeForge::default()
    };
    forge
        .thread
        .push(bot(4, &format!("<!-- loom:verdict-sha sha={H2} verdict=approved -->")));
    // A roll after handback does not cut the review cycle short.
    forge
        .thread
        .push(bot(40, &format!("<!-- loom:doctor-grant-roll receipt=3 head={H2} -->")));
    for (id, key, verdict) in [(5, "ee", "approve"), (6, "market", "escalate")] {
        forge.thread.push(bot(
            id,
            &format!("<!-- RATIFY-KEY: {key} verdict={verdict} block=o/r#21 sha={H2} reviewer=ratification-{key} date=2026-12-06T00:00:00Z -->"),
        ));
    }
    let market = forge.thread.last_mut().unwrap();
    let original = market["body"].as_str().unwrap().to_owned();
    market["body"] = original.replace("block=o/r#21", "block=o/r#22").into();
    assert!(current_work(&forge).is_empty(), "another PR's key cannot close this grant");
    let trusted = TrustedComments::filtered(&policy(), forge.thread.clone());
    let strict = PullMarkers::from_trusted_bounded(&trusted, "o/r", 21, 1);
    assert!(
        strict.thrash_record_due.is_none(),
        "the same foreign key cannot create a thrash park"
    );
    forge.thread.last_mut().unwrap()["body"] = original.into();
    let owed = current_work(&forge);
    assert_eq!(owed.len(), 1);
    assert!(owed[0].1.close && owed[0].1.route);
    apply(Some(&mut forge), &owed);
    assert_eq!(forge.labels, ["loom:pr", "loom:blocked", OPERATOR]);
    assert!(current_work(&forge).is_empty());
}

#[test]
fn a_roll_before_push_restores_one_launch_per_grant_across_dispatches() {
    for removed in [false, true] {
        let mut forge = FakeForge::capped(H1);
        if !removed {
            forge.labels.retain(|label| label != OPERATOR);
        }
        let g = grant(3, H1);
        for (attempt, sweep) in ["departing", "replacement"].into_iter().enumerate() {
            if attempt == 1 {
                let mut edited = forge.thread.clone();
                *edited.iter_mut().find(|row| row["id"] == g.id).unwrap() = grant_record(g.id, H2);
                assert!(
                    doctor_grant::read(&edited, &policy(), "o/r#21")
                        .standing
                        .is_none(),
                    "the same grant ID cannot transfer its retry to another head"
                );
                if removed {
                    // This application is newer than the original cap recommendation.
                    forge.operator_event =
                        Some(("loom-self[bot]".into(), "2026-12-02T00:00:00Z".parse().unwrap()));
                }
                // A refused launch writes its own cancelled row. It must
                // neither spend the replacement pass nor reset the roll bound.
                let refused = launch_with(&mut forge, 21, &g, &policy(), "preflight", || {
                    Err::<(), _>(StepRefusal::new("spawn_failed", "no child"))
                })
                .unwrap_err();
                assert_eq!(refused.reason, "spawn_failed");
            }
            let (_, receipt) =
                launch_with(&mut forge, 21, &g, &policy(), sweep, || Ok(())).unwrap();
            assert_eq!(receipt.restore_routing, removed);
            let proof =
                format!("<!-- loom:doctor-grant-roll receipt={} head={H1} -->", receipt.comment);
            ConsumeForge::comment(&mut forge, 21, &proof).unwrap();
            let work = current_work(&forge);
            assert_eq!(work.len(), 1, "roll of {sweep} needs reconciliation");
            forge.peer_doctor_lease = true;
            apply(Some(&mut forge), &work);
            assert!(doctor_grant::read(&forge.thread, &policy(), "o/r#21")
                .standing
                .is_none());
            forge.peer_doctor_lease = false;
            // A lost receipt edit must leave the old grant reserved until
            // the next gather verifies inbox history and finishes the write.
            forge.fail_patch = true;
            apply(Some(&mut forge), &work);
            assert!(doctor_grant::read(&forge.thread, &policy(), "o/r#21")
                .standing
                .is_none());
            forge.fail_patch = false;
            apply(Some(&mut forge), &work);
            apply(Some(&mut forge), &work);
            assert_eq!(has(&forge.labels, OPERATOR), removed);
            assert_eq!(
                doctor_grant::read(&forge.thread, &policy(), "o/r#21")
                    .standing
                    .is_some(),
                attempt == 0
            );
            assert!(current_work(&forge).is_empty());
        }
        refusal(
            REASON_CONSUMED,
            consume_with(&mut forge, 21, &g, &policy(), "third").unwrap_err(),
        );
    }
}

#[test]
fn only_a_cli_stopped_by_the_roll_can_reserve_the_grant_again() {
    use crate::auto_update::pause_manifest::{DoctorStop, ManifestItem};
    use crate::auto_update::pause_roll::teardown::tests::stop_observed_cli;
    for (cli, scoped, ordinary_failure) in [
        ("opencode", false, false),
        ("opencode", true, false),
        ("opencode", true, true),
        ("claude", false, false),
        ("claude", true, false),
        ("claude", false, true),
        ("claude", true, true),
    ] {
        let g = grant(3, H1);
        let mut forge = FakeForge::capped(H1);
        let receipt = consume_with(&mut forge, 21, &g, &policy(), "departing").unwrap();
        let report = stop_observed_cli(cli, scoped, ordinary_failure);
        let mut item: ManifestItem = serde_json::from_value(serde_json::json!({
            "id":"departing","kind":"sweep","repo":".","disposition":"requeue","status":"planned",
            "pr":21,"step":"doctor"
        }))
        .unwrap();
        item.record_doctor_stop(&report);
        let confirmed = item.roll_step_release().unwrap().doctor_stop == DoctorStop::Confirmed;
        assert_eq!(confirmed, !ordinary_failure, "{cli} scoped={scoped}: {report:?}");
        let head = if confirmed { H1 } else { "unconfirmed" };
        ConsumeForge::comment(
            &mut forge,
            21,
            &format!("<!-- loom:doctor-grant-roll receipt={} head={head} -->", receipt.comment),
        )
        .unwrap();
        let owed = current_work(&forge);
        apply(Some(&mut forge), &owed);
        assert!(has(&forge.labels, OPERATOR));
        let retry = consume_with(&mut forge, 21, &g, &policy(), "replacement");
        if ordinary_failure {
            refusal(REASON_CONSUMED, retry.unwrap_err());
        } else {
            retry.unwrap();
        }
    }
}

#[test]
fn a_roll_after_push_without_handback_spends_the_grant_and_returns_the_inbox() {
    let mut forge = FakeForge::capped(H1);
    let g = grant(3, H1);
    let receipt = consume_with(&mut forge, 21, &g, &policy(), "departing").unwrap();
    forge.head = Some(H2.into());
    let proof = format!("<!-- loom:doctor-grant-roll receipt={} head={H2} -->", receipt.comment);
    ConsumeForge::comment(&mut forge, 21, &proof).unwrap();
    let work = current_work(&forge);
    assert_eq!(work.len(), 1);
    apply(Some(&mut forge), &work);
    assert!(has(&forge.labels, OPERATOR));
    assert!(current_work(&forge).is_empty());
    forge.head = Some(H1.into());
    refusal(
        REASON_CONSUMED,
        consume_with(&mut forge, 21, &g, &policy(), "again").unwrap_err(),
    );
}

#[test]
fn roll_reconciliation_requires_trusted_evidence_for_this_receipt_and_rechecks_the_head() {
    let g = grant(3, H1);
    let mut forge = FakeForge::capped(H1);
    let receipt = consume_with(&mut forge, 21, &g, &policy(), "departing").unwrap();
    let proof = format!("<!-- loom:doctor-grant-roll receipt={} head={H1} -->", receipt.comment);
    forge.thread.push(serde_json::json!({"id": 80, "body": proof, "user":{"login":"outsider"}, "author_association":"NONE"}));
    ConsumeForge::comment(
        &mut forge,
        21,
        &format!("<!-- loom:doctor-grant-roll receipt=999 head={H1} -->"),
    )
    .unwrap();
    assert!(current_work(&forge).is_empty());
    ConsumeForge::comment(&mut forge, 21, &proof).unwrap();
    let planned = current_work(&forge);
    forge.head = Some(H2.into());
    apply(Some(&mut forge), &planned);
    assert!(!has(&forge.labels, OPERATOR), "stale work cannot settle this head");
    let fresh = current_work(&forge);
    apply(Some(&mut forge), &fresh);
    assert!(has(&forge.labels, OPERATOR));
    assert!(doctor_grant::read(&forge.thread, &policy(), "o/r#21")
        .standing
        .is_none());
}

#[test]
fn an_unconfirmed_stop_or_withdrawn_grant_only_restores_the_inbox() {
    for (head, withdrawn) in [("unconfirmed", false), (H1, true)] {
        let mut forge = FakeForge::capped(H1);
        let g = grant(3, H1);
        let receipt = consume_with(&mut forge, 21, &g, &policy(), "departing").unwrap();
        let proof =
            format!("<!-- loom:doctor-grant-roll receipt={} head={head} -->", receipt.comment);
        ConsumeForge::comment(&mut forge, 21, &proof).unwrap();
        if withdrawn {
            forge.thread.retain(|row| row["id"] != g.id);
        }
        let work = current_work(&forge);
        apply(Some(&mut forge), &work);
        assert!(has(&forge.labels, OPERATOR));
        let read = doctor_grant::read(&forge.thread, &policy(), "o/r#21");
        assert!(read.standing.is_none() && read.consumed.is_some());
        assert!(current_work(&forge).is_empty());
    }
}

#[test]
fn trusted_no_fix_at_the_granted_head_restores_routing_without_reopening_the_cycle() {
    let p = policy();
    let mut forge = FakeForge::capped(H1);
    let g = grant(3, H1);
    forge.thread.insert(2, verdict(H1));
    let receipt = consume_with(&mut forge, 21, &g, &p, "step-doctor-21-1").unwrap();
    let proof = |head| format!("<!-- loom:doctor-no-fix head={head} -->\nNo fix was needed.");
    forge
        .thread
        .push(serde_json::json!({"id": 101, "body": proof(H1),
        "user": {"login": "outsider"}, "author_association": "NONE"}));
    forge.thread.push(bot(102, &proof(H2)));
    assert!(current_work(&forge).is_empty());

    forge.thread.retain(|r| r["id"] != g.id);
    assert!(current_work(&forge).is_empty());
    forge.thread.push(bot(103, &proof(H1)));
    let owed = current_work(&forge);
    assert_eq!(owed.len(), 1);
    assert!(owed[0].1.route && !owed[0].1.close);
    apply(Some(&mut forge), &owed);
    assert!(has(&forge.labels, OPERATOR));
    ConsumeForge::remove_label(&mut forge, 21, OPERATOR).unwrap();
    apply(Some(&mut forge), &owed);
    assert!(!has(&forge.labels, OPERATOR));
    assert!(current_work(&forge).is_empty());
    let read = doctor_grant::read(&forge.thread, &p, "o/r#21");
    assert!(read.standing.is_none());
    let cycle = read.consumed.unwrap();
    assert_eq!(cycle.comment, receipt.comment);
    assert!(cycle.stops_doctor_at(Some(H1)));
    assert!(!cycle.stops_doctor_at(Some(H2)));
}

#[test]
fn a_replacement_grant_inherits_routing_from_an_unsettled_reservation() {
    let p = policy();
    let mut forge = FakeForge::capped(H1);
    consume_with(&mut forge, 21, &grant(3, H1), &p, "step-doctor-21-1").unwrap();
    assert!(!has(&forge.labels, OPERATOR));
    assert!(current_work(&forge).is_empty());

    forge.thread.push(grant_record(100, H1));
    let next = consume_with(&mut forge, 21, &grant(100, H1), &p, "step-doctor-21-2").unwrap();
    assert!(next.restore_routing);
}

#[test]
fn a_replacement_at_the_pushed_head_inherits_the_interrupted_pass_inbox() {
    // The departing host may publish its roll record before or after a peer
    // reserves the replacement; the inbox debt survives either order, and
    // the operator deleting the original grant comment first.
    for (roll_first, withdrawn) in [(true, false), (false, false), (true, true), (false, true)] {
        replacement_inherits_inbox(roll_first, withdrawn);
    }
}

fn replacement_inherits_inbox(roll_first: bool, withdrawn: bool) {
    let mut forge = FakeForge::capped(H1);
    let first = consume_with(&mut forge, 21, &grant(3, H1), &policy(), "first").unwrap();
    forge.head = Some(H2.into());
    let roll = format!("<!-- loom:doctor-grant-roll receipt={} head={H2} -->", first.comment);
    let mut stale = Vec::new();
    if roll_first {
        ConsumeForge::comment(&mut forge, 21, &roll).unwrap();
        stale = current_work(&forge);
        assert_eq!(stale.len(), 1);
    }

    if withdrawn {
        forge.thread.retain(|row| row["id"] != 3);
    }
    forge.thread.push(grant_record(100, H2));
    let next = consume_with(&mut forge, 21, &grant(100, H2), &policy(), "next").unwrap();
    assert!(next.restore_routing, "roll_first={roll_first} withdrawn={withdrawn}");
    if !roll_first {
        ConsumeForge::comment(&mut forge, 21, &roll).unwrap();
    }
    apply(Some(&mut forge), &stale);
    assert!(!has(&forge.labels, OPERATOR));

    ConsumeForge::comment(&mut forge, 21, &format!("<!-- loom:doctor-no-fix head={H2} -->"))
        .unwrap();
    let owed = current_work(&forge);
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].1.cycle.comment, next.comment);
    apply(Some(&mut forge), &owed);
    assert!(has(&forge.labels, OPERATOR));
    assert!(current_work(&forge).is_empty());
}

#[test]
fn a_stale_close_cannot_route_over_the_next_doctor_lease_or_receipt() {
    let p = policy();
    let mut forge = FakeForge {
        thread: thread_after_pass(true, true),
        head: Some(H2.into()),
        labels: vec![CHANGES.into(), "loom:blocked".into()],
        timeline: vec![serde_json::json!({"event": "commented", "id": 3})],
        ..FakeForge::default()
    };
    let stale = current_work(&forge);
    assert_eq!(stale.len(), 1);
    assert!(stale[0].1.route);

    // A second dispatcher acquired the lease but has yet to post its receipt.
    forge.peer_doctor_lease = true;
    apply(Some(&mut forge), &stale);
    assert!(forge.writes.is_empty());

    forge.thread.push(grant_record(100, H2));
    let next = consume_with(&mut forge, 21, &grant(100, H2), &p, "step-doctor-21-2").unwrap();
    assert!(next.restore_routing);
    forge.labels.push(TREATING.into());
    let writes = forge.writes.len();
    apply(Some(&mut forge), &stale);
    assert_eq!(forge.writes.len(), writes);

    // Even if the second pass already released its lease, only its own
    // receipt can restore the inbox it inherited.
    forge.labels.retain(|label| label != TREATING);
    forge.peer_doctor_lease = false;
    forge
        .thread
        .push(bot(102, &format!("<!-- loom:doctor-no-fix head={H2} -->")));
    apply(Some(&mut forge), &stale);
    assert_eq!(forge.writes.len(), writes);
    let now = current_work(&forge);
    assert_eq!(now[0].1.cycle.comment, next.comment);
    apply(Some(&mut forge), &now);
    assert!(has(&forge.labels, OPERATOR));
}

#[test]
fn a_changed_scope_or_independent_live_hold_is_preserved() {
    let p = policy();
    let g = grant(3, H1);
    let mut edited = FakeForge::capped(H1);
    edited.thread[3] =
        operator(3, &format!("<!-- loom:doctor-cycle-grant head={H1} -->\ndocumentation only"));
    refusal(
        REASON_GONE,
        consume_with(&mut edited, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );
    for change in [
        "actor",
        "time",
        "unread",
        "no-recommendation",
        "park",
        "decision",
        "frozen",
        "linked",
    ] {
        let mut f = FakeForge::capped(H1);
        match change {
            "actor" => f.operator_event.as_mut().unwrap().0 = "human".into(),
            "time" => {
                f.operator_event.as_mut().unwrap().1 = "2026-12-02T00:00:00Z".parse().unwrap()
            }
            "unread" => f.operator_event = None,
            "no-recommendation" => {
                f.thread.remove(2);
            }
            "park" => f.body = "<!-- loom:park by=human reason=\"wait\" -->".into(),
            "decision" => f.body = DECISION.into(),
            "frozen" => f.labels.push("loom:frozen".into()),
            "linked" => {
                let ls = [OPERATOR.to_owned()];
                let links = std::collections::BTreeMap::from([(
                    7,
                    crate::worktree_ops::gh::LinkageKind::Closes,
                )]);
                f.linked =
                    LinkedIssueLabels::new([(7, ls.as_slice())].into_iter(), Some(&links), false);
            }
            _ => unreachable!(),
        }
        refusal(
            REASON_ROUTING,
            consume_with(&mut f, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
        );
        assert!(f.writes.iter().all(|w| w.starts_with("read:")), "{change}");
        assert!(has(&f.labels, OPERATOR));
    }
}

const DECISION: &str = r#"
```decision
{"question":"Which option?","options":[{"id":"a","label":"A","why":"First."},{"id":"b","label":"B","why":"Second."}]}
```"#;

#[test]
fn an_operator_decision_added_after_reservation_stops_the_launch() {
    let p = policy();
    let g = grant(3, H1);
    let mut forge = FakeForge::capped(H1);
    forge.decision_on_reservation = Some(DECISION.into());
    refusal(
        REASON_ROUTING,
        launch_with(&mut forge, 21, &g, &p, "step-doctor-21-1", || -> Result<(), _> {
            panic!("Doctor cannot launch over the decision")
        })
        .unwrap_err(),
    );
    assert!(!forge.writes.iter().any(|w| w.starts_with("remove:")));
    assert!(has(&forge.labels, OPERATOR));
    assert!(doctor_grant::read(&forge.thread, &p, "o/r#21")
        .standing
        .is_some());
}

/// #17778: a ratification hold the ee key's rejection released leaves its
/// park record in the PR body. The consumption classifies through the draw's
/// rule: the pass the draw admitted is consumed, and a park the grant does
/// not lift refuses it before any write.
#[test]
fn the_consumption_admits_a_released_hold_s_leftover_record_as_the_draw_did() {
    use crate::champion_hold::ratification::{HOLD_MARKER, RELEASED_MARKER};
    let stamped = |mut record: Value, at: &str| {
        record["created_at"] = at.into();
        record
    };
    let p = policy();
    let g = grant(3, H1);
    let leftover = crate::park_record::render_park(
        &[],
        Some(crate::champion_hold::HOLD_BY),
        Some("2026-12-22T15:11:22Z"),
        Some(crate::champion_hold::ratification::HOLD_REASON),
    );
    let human = r#"<!-- loom:park by=human at=2026-12-24T00:00:00Z reason="parked until after the tapeout" -->"#;
    let forge = |body: String| FakeForge {
        thread: vec![
            stamped(bot(1, &format!("{HOLD_MARKER}\nheld")), "2026-12-22T15:11:22Z"),
            stamped(
                bot(
                    2,
                    &format!("{RELEASED_MARKER}\n<!-- champion:ratification-doctor head={H1} -->"),
                ),
                "2026-12-22T15:21:18Z",
            ),
            bot(10, "<!-- loom:doctor-cycle-cap -->\nparked"),
            grant_record(3, H1),
        ],
        head: Some(H1.into()),
        labels: vec![CHANGES.into(), "loom:blocked".into()],
        body,
        ..FakeForge::default()
    };
    // What a dispatcher that read this PR would draw.
    let draw = |forge: &FakeForge| {
        let trusted = TrustedComments::filtered(&p, forge.thread.clone());
        let mut m = PullMarkers::from_trusted_bounded(&trusted, "o/r", 21, 5)
            .with_cycle_grant(&trusted, &p, "o/r#21");
        m.bind_cycle_grant(Some(H1));
        assert!(!m.champion_hold, "the hold is released");
        let pull = PullInput {
            number: 21,
            labels: forge.labels.clone(),
            body: Some(forge.body.clone()),
            markers: m,
            ..PullInput::default()
        };
        decide_pr(&pull, &canonical_labels(&pull.labels)).1
    };

    let mut admitted = forge(format!("A change.\n\n{leftover}\n"));
    assert_eq!(draw(&admitted), Verdict::Step(Step::Doctor));
    assert!(
        !consume_with(&mut admitted, 21, &g, &p, "step-doctor-21-1")
            .unwrap()
            .restore_routing
    );
    assert!(
        admitted.writes[2].starts_with("comment:<!-- loom:doctor-cycle-grant consumed"),
        "{:?}",
        admitted.writes
    );

    let mut refused = forge(format!("A change.\n\n{leftover}\n\n{human}\n"));
    assert_ne!(draw(&refused), Verdict::Step(Step::Doctor));
    refusal(
        REASON_ROUTING,
        consume_with(&mut refused, 21, &g, &p, "step-doctor-21-1").unwrap_err(),
    );
    assert!(refused.writes.iter().all(|w| w.starts_with("read:")), "no write");
}

/// #17778: a grant standing at the PR's head that admits no Doctor step is
/// reported with the draw's reason, once per grant and reason per daemon. An
/// admitted grant is no refusal, and neither is a grant at another head.
#[test]
fn a_standing_grant_the_draw_refuses_is_reported_once_per_grant_and_reason() {
    let slug = "grant-refusals/o";
    let p = policy();
    let trusted = TrustedComments::filtered(&p, FakeForge::capped(H1).thread);
    let m = PullMarkers::from_trusted_bounded(&trusted, slug, 21, 5).with_cycle_grant(
        &trusted,
        &p,
        &format!("{slug}#21"),
    );
    let mut parked = row(21, &[CHANGES, "loom:blocked"]);
    let key = (slug.to_string(), 21, 3);
    let reported = || {
        let ledger = ledger().lock().unwrap();
        ledger
            .refused
            .get(&key)
            .and_then(|seen| seen.last().cloned())
    };
    let report = |markers: &PullMarkers, head: Option<&str>, row: &RestIssue| {
        note_refusal(slug, &bound_pull(row, markers, head), markers);
    };
    report(&m, Some(H1), &parked);
    parked.body = Some(
        "A change.\n\n<!-- loom:park by=human at=2026-12-24T00:00:00Z reason=\"parked until after \
         the tapeout\" -->\n"
            .to_string(),
    );
    report(&m, Some(H2), &parked);
    report(&m, None, &parked);
    assert_eq!(reported(), None, "admitted, at another head, or no verified head");
    report(&m, Some(H1), &parked);
    assert_eq!(reported().as_deref(), Some("independent_park"));
    parked.labels.push("loom:frozen".into());
    report(&m, Some(H1), &parked);
    assert_eq!(reported().as_deref(), Some("frozen_label"), "a new reason is reported");
    // Not capped: an ordinary Doctor step, which consults no grant.
    let uncapped = FakeForge {
        thread: vec![
            bot(1, "<!-- champion:merge-risk-hold -->\nheld"),
            grant_record(3, H1),
        ],
        ..FakeForge::default()
    };
    let trusted = TrustedComments::filtered(&p, uncapped.thread);
    let m = PullMarkers::from_trusted_bounded(&trusted, slug, 21, 5).with_cycle_grant(
        &trusted,
        &p,
        &format!("{slug}#21"),
    );
    report(&m, Some(H1), &parked);
    assert_eq!(reported().as_deref(), Some("frozen_label"), "uncapped: nothing new");
}

fn bound_pull(row: &RestIssue, markers: &PullMarkers, head: Option<&str>) -> PullInput {
    let mut bound = markers.clone();
    bound.bind_cycle_grant(head);
    super::super::gather::pull_from_row(row, bound)
}
