use super::*;
use chrono::TimeZone;
use serde_json::json;

const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
const OTHER: &str = "ed058db8c0000000000000000000000000000000";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 6, 13, 46, 32).unwrap()
}

fn comment(sha: &str, verdict: &str, at: &str) -> Value {
    json!({
        "body": format!("review text\n\n<!-- loom:verdict-sha sha={sha} verdict={verdict} -->"),
        "created_at": at,
    })
}

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

fn input<'a>(
    verdict: VerdictKind,
    comments: Option<&'a [Value]>,
    labels: Option<&'a [String]>,
    overrule: &'a str,
) -> GateInput<'a> {
    GateInput {
        verdict,
        sha: HEAD,
        comments,
        labels,
        overrule,
        resuming_approval: false,
        now: now(),
        window_secs: DEFAULT_WINDOW_SECS,
        review_started: Some(now()),
        issues: Some(&[]),
        own_sweep: None,
        acknowledged: &[],
        own_runtime: None,
    }
}

const RATIONALE: &str =
    "file-size budget was restored in 1a2b3c and the timeout concern is moot: no change here";

#[test]
fn same_head_contradiction_is_refused() {
    // The #10578 shape: changes-requested at 13:40, approve at 13:46, same head.
    let c = [comment(HEAD, "changes-requested", "2026-10-06T13:40:31Z")];
    let l = labels(&["loom:changes-requested"]);
    let d = decide(&input(VerdictKind::Approved, Some(&c), Some(&l), ""));
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("--overrules-prior")), "{d:?}");
    assert_eq!(d.render().1, EXIT_REFUSE);
}

#[test]
fn same_head_contradiction_with_overrule_is_allowed() {
    let c = [comment(HEAD, "changes-requested", "2026-10-06T10:00:00Z")];
    let l = labels(&["loom:changes-requested"]);
    let short = decide(&input(VerdictKind::Approved, Some(&c), Some(&l), "fixed"));
    assert!(matches!(short, Decision::Refuse(_)), "a token is not a rationale");
    let d = decide(&input(VerdictKind::Approved, Some(&c), Some(&l), RATIONALE));
    assert!(matches!(&d, Decision::Proceed(m) if m.contains("overruling")), "{d:?}");
}

#[test]
fn moved_head_approves_normally() {
    let c = [comment(OTHER, "changes-requested", "2026-10-06T13:40:31Z")];
    let l = labels(&["loom:review-requested"]);
    let d = decide(&input(VerdictKind::Approved, Some(&c), Some(&l), ""));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn ci_failure_label_blocks_approve_even_with_overrule() {
    let l = labels(&["loom:review-requested", "loom:ci-failure"]);
    let d = decide(&input(VerdictKind::Approved, Some(&[]), Some(&l), RATIONALE));
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("loom:ci-failure")), "{d:?}");
    // A changes-requested verdict is not blocked by it.
    let d = decide(&input(VerdictKind::ChangesRequested, Some(&[]), Some(&l), ""));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn unread_state_never_passes_an_approval() {
    let l = labels(&[]);
    assert!(matches!(
        decide(&input(VerdictKind::Approved, None, Some(&l), "")),
        Decision::Refuse(_)
    ));
    assert!(matches!(
        decide(&input(VerdictKind::Approved, Some(&[]), None, "")),
        Decision::Refuse(_)
    ));
    // changes-requested is the safe direction: it still posts.
    assert!(matches!(
        decide(&input(VerdictKind::ChangesRequested, None, None, "")),
        Decision::Proceed(_)
    ));
}

#[test]
fn concurrent_same_verdict_is_deduped_inside_the_window_only() {
    let l = labels(&["loom:reviewing"]);
    for verdict in [VerdictKind::Approved, VerdictKind::ChangesRequested] {
        let token = verdict.marker_token();
        let fresh = [comment(HEAD, token, "2026-10-06T13:44:00Z")];
        let d = decide(&input(verdict, Some(&fresh), Some(&l), ""));
        assert!(matches!(d, Decision::Dedupe(_)), "{token}: {d:?}");
        assert_eq!(d.render().1, EXIT_DEDUPE);
        let old = [comment(HEAD, token, "2026-10-06T12:00:00Z")];
        let d = decide(&input(verdict, Some(&old), Some(&l), ""));
        assert!(matches!(d, Decision::Proceed(_)), "{token}: {d:?}");
    }
}

#[test]
fn changes_requested_after_same_head_approval_is_allowed() {
    // The safe direction: a later Judge may always block.
    let c = [comment(HEAD, "approved", "2026-10-06T13:45:00Z")];
    let l = labels(&["loom:pr"]);
    let d = decide(&input(VerdictKind::ChangesRequested, Some(&c), Some(&l), ""));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn newest_marker_at_this_head_wins_and_abbreviations_match() {
    let c = [
        comment(HEAD, "changes-requested", "2026-10-06T09:00:00Z"),
        comment(&HEAD[..9], "approved", "2026-10-06T10:00:00Z"),
        comment(OTHER, "changes-requested", "2026-10-06T11:00:00Z"),
    ];
    let m = latest_marker_for(&c, HEAD).expect("marker");
    assert_eq!(m.verdict, VerdictKind::Approved);
    assert_eq!(m.sha, &HEAD[..9]);
    assert!(latest_marker_for(&c, "deadbeef").is_none());
    assert!(!same_sha("846ed4", HEAD), "under 7 chars never matches");
}

#[test]
fn label_transition_is_exclusive() {
    let (add, remove) = transition(VerdictKind::Approved);
    assert_eq!(add, ["loom:pr"]);
    for l in [
        "loom:changes-requested",
        "loom:ci-failure",
        "loom:reviewing",
        "loom:review-requested",
    ] {
        assert!(remove.contains(&l), "approve must remove {l}");
    }
    let (add, remove) = transition(VerdictKind::ChangesRequested);
    assert_eq!(add, ["loom:changes-requested"]);
    assert!(remove.contains(&"loom:pr"));
    assert!(!remove.contains(&"loom:ci-failure"), "a CR keeps its CI companion");

    let after = labels(&["loom:pr", "loom:changes-requested", "loom:ci-failure"]);
    assert_eq!(
        label_problems(VerdictKind::Approved, &after),
        vec![
            "still carries loom:changes-requested",
            "still carries loom:ci-failure"
        ]
    );
    assert_eq!(
        label_problems(VerdictKind::Approved, &labels(&["loom:important"])),
        vec!["missing loom:pr"]
    );
    assert!(label_problems(VerdictKind::Approved, &labels(&["loom:pr"])).is_empty());
}

#[test]
fn label_repair_rechecks_the_reviewed_head() {
    assert_eq!(
        repair_command(10605, "o/r", VerdictKind::Approved, HEAD),
        format!("loom-daemon forge verdict-labels 10605 --repo o/r --verdict approved --expected-head-sha {HEAD} --repair")
    );
}

#[test]
fn label_names_reads_rest_shapes() {
    let list = json!([{"name": "loom:pr"}, {"name": "x"}]);
    assert_eq!(label_names(&list).unwrap(), labels(&["loom:pr", "x"]));
    let issue = json!({"labels": [{"name": "loom:pr"}]});
    assert_eq!(label_names(&issue).unwrap(), labels(&["loom:pr"]));
    assert!(label_names(&json!({"message": "Not Found"})).is_none());
}

// --- cross-host arbitration (#10581) ----------------------------------------

#[test]
fn count_markers_counts_only_this_head_and_verdict() {
    let cs = vec![
        comment(HEAD, "changes-requested", "2026-10-06T13:40:00Z"),
        comment(HEAD, "changes-requested", "2026-10-06T13:41:00Z"),
        comment(HEAD, "approved", "2026-10-06T13:42:00Z"),
        comment(OTHER, "changes-requested", "2026-10-06T13:43:00Z"),
    ];
    assert_eq!(count_markers(&cs, HEAD, VerdictKind::ChangesRequested), 2);
    assert_eq!(count_markers(&cs, HEAD, VerdictKind::Approved), 1);
    assert_eq!(count_markers(&cs, &HEAD[..10], VerdictKind::Approved), 1);
}

/// Two callers both read an empty forge (gate saw 0 opposite markers) and both
/// wrote. Whichever of them re-reads, changes-requested wins.
#[test]
fn two_callers_that_both_passed_the_gate_converge_on_changes_requested() {
    let both = vec![
        comment(HEAD, "approved", "2026-10-06T13:46:00Z"),
        comment(HEAD, "changes-requested", "2026-10-06T13:46:01Z"),
    ];
    let approver = reconcile(VerdictKind::Approved, HEAD, 0, 0, "", Some(&both), || None);
    assert!(matches!(approver, Reconciled::Superseded(_)), "{approver:?}");
    assert_eq!(approver.render().1, EXIT_SUPERSEDED);
    let rejecter = reconcile(VerdictKind::ChangesRequested, HEAD, 0, 0, "", Some(&both), || None);
    assert!(matches!(rejecter, Reconciled::Prevails(_)), "{rejecter:?}");
    assert_eq!(rejecter.render().1, 0);
}

/// The store-then-load argument: the earlier writer may not see the later one,
/// but the later one always sees the earlier one, and CR still wins.
#[test]
fn the_earlier_writer_may_miss_its_rival_and_the_later_one_still_arbitrates() {
    let only_approval = vec![comment(HEAD, "approved", "2026-10-06T13:46:00Z")];
    assert_eq!(
        reconcile(VerdictKind::Approved, HEAD, 0, 0, "", Some(&only_approval), || None),
        Reconciled::Stable
    );
    assert!(matches!(
        reconcile(VerdictKind::ChangesRequested, HEAD, 0, 0, "", Some(&only_approval), || None),
        Reconciled::Prevails(_)
    ));
}

#[test]
fn an_opposite_marker_the_gate_already_saw_is_not_a_race() {
    // An approval that overruled an earlier changes-requested (gate saw 1).
    let cs = vec![
        comment(HEAD, "changes-requested", "2026-10-06T13:00:00Z"),
        comment(HEAD, "approved", "2026-10-06T13:46:00Z"),
    ];
    assert_eq!(
        reconcile(VerdictKind::Approved, HEAD, 1, 0, "", Some(&cs), || None),
        Reconciled::Stable
    );
    // Another head's verdicts are irrelevant.
    let other = vec![comment(OTHER, "changes-requested", "2026-10-06T13:46:00Z")];
    assert_eq!(
        reconcile(VerdictKind::Approved, HEAD, 0, 0, "", Some(&other), || None),
        Reconciled::Stable
    );
}

#[test]
fn an_unread_reconcile_is_never_stable() {
    let r = reconcile(VerdictKind::Approved, HEAD, 0, 0, "", None, || None);
    assert_eq!(r, Reconciled::Unread);
    assert_ne!(r.render().1, 0);
}

fn with_id(mut c: Value, id: u64, nonce: &str) -> Value {
    c["id"] = json!(id);
    let body = format!("{}\n<!-- loom:verdict-nonce={nonce} -->", c["body"].as_str().unwrap());
    c["body"] = json!(body);
    c
}

/// Two hosts both gate against an empty comment list, both post the same
/// verdict, and both re-read: exactly one of them (the lower comment id) stands.
#[test]
fn identical_verdicts_that_both_passed_the_gate_arbitrate_by_lowest_id() {
    for verdict in ["approved", "changes-requested"] {
        let kind = parse_verdict(verdict).unwrap();
        let both = vec![
            with_id(comment(HEAD, verdict, "2026-10-06T13:46:00Z"), 100, "host-a"),
            with_id(comment(HEAD, verdict, "2026-10-06T13:46:01Z"), 101, "host-b"),
        ];
        assert_eq!(reconcile(kind, HEAD, 0, 0, "host-a", Some(&both), || None), Reconciled::Stable);
        let loser = reconcile(kind, HEAD, 0, 0, "host-b", Some(&both), || None);
        assert_eq!(loser, Reconciled::Duplicate(101));
        assert_eq!(loser.render().1, EXIT_DUPLICATE);
        // The earlier host re-reading late (after the loser withdrew) is still stable.
        assert_eq!(
            reconcile(kind, HEAD, 0, 0, "host-a", Some(&both[..1]), || None),
            Reconciled::Stable
        );
    }
}

/// An identical marker the gate already saw is a deliberate re-review, not a race.
#[test]
fn an_identical_marker_the_gate_already_saw_is_not_a_duplicate() {
    let cs = vec![
        with_id(comment(HEAD, "approved", "2026-10-06T12:00:00Z"), 90, "old"),
        with_id(comment(HEAD, "approved", "2026-10-06T13:46:00Z"), 100, "mine"),
    ];
    assert_eq!(
        reconcile(VerdictKind::Approved, HEAD, 0, 90, "mine", Some(&cs), || None),
        Reconciled::Stable
    );
}

#[test]
fn a_deduped_caller_is_stable_without_a_comment_of_its_own() {
    let cs = vec![with_id(
        comment(HEAD, "approved", "2026-10-06T13:46:00Z"),
        100,
        "other",
    )];
    assert_eq!(
        reconcile(VerdictKind::Approved, HEAD, 0, 0, "", Some(&cs), || None),
        Reconciled::Stable
    );
}

// --- #15992: a successful re-read that does not list the caller's comment ---

/// The #14046 shape: the comment was posted, the listing read succeeded and
/// does not contain it. That is neither a failed read nor a stable one.
#[test]
fn a_posted_verdict_missing_from_a_successful_reread_is_own_not_visible() {
    let cs = vec![with_id(
        comment(HEAD, "approved", "2026-10-06T13:46:00Z"),
        100,
        "other",
    )];
    let r = reconcile(VerdictKind::Approved, HEAD, 0, 0, "mine", Some(&cs), || None);
    assert_eq!(r, Reconciled::OwnNotVisible("mine".to_string()));
    assert_ne!(r, Reconciled::Unread, "the read did not fail");
    assert_ne!(r, Reconciled::Stable, "arbitration is impossible until it is listed");
    let (line, code) = r.render();
    assert_eq!(code, 1, "a caller that knows only `UNREAD` still fails closed");
    assert!(
        line.starts_with("LOOM-VERDICT-RECONCILE UNREAD OWN-NOT-VISIBLE nonce=mine "),
        "{line}"
    );
    assert!(line.contains("posted"), "{line}");
    assert!(line.contains("not a failed read"), "{line}");
    assert!(!line.contains("could not be re-read"), "{line}");
    assert!(
        line.len() < 300,
        "post-verdict.sh keeps only the first 300 chars: {}",
        line.len()
    );
    // A failed read keeps its own, different answer.
    let unread = Reconciled::Unread.render();
    assert_eq!(
        unread,
        (
            "LOOM-VERDICT-RECONCILE UNREAD the PR's comments could not be re-read".to_string(),
            1
        )
    );
}

#[test]
fn the_visibility_wait_is_bounded_by_its_named_constants() {
    const { assert!(OWN_VISIBILITY_ATTEMPTS >= 2, "no re-read would ever happen") };
    assert_eq!(
        OWN_VISIBILITY_MAX_ADDED_WAIT,
        OWN_VISIBILITY_BACKOFF * (OWN_VISIBILITY_ATTEMPTS - 1),
        "the cap is the whole budget, so it can never be exceeded"
    );
}

/// `reconcile_until_visible` over a scripted reader: the outcome, the read
/// count it reports, and every pause it took. A reader that runs out of script
/// fails (`None`), so an exhausted script shows up as `Unread`.
fn visible_after(
    answers: Vec<Option<Vec<Value>>>,
    nonce: &str,
) -> (Reconciled, u32, Vec<Duration>) {
    visible_after_as(VerdictKind::Approved, answers, nonce)
}

/// [`visible_after`] for a caller that posted `verdict`.
fn visible_after_as(
    verdict: VerdictKind,
    answers: Vec<Option<Vec<Value>>>,
    nonce: &str,
) -> (Reconciled, u32, Vec<Duration>) {
    let mut answers = answers.into_iter();
    let mut calls = 0;
    let mut sleeps = Vec::new();
    let (outcome, reads) = reconcile_until_visible(
        || {
            calls += 1;
            let comments = answers.next().unwrap_or(None);
            reconcile(verdict, HEAD, 0, 0, nonce, comments.as_deref(), || None)
        },
        |d| sleeps.push(d),
    );
    assert_eq!(
        usize::try_from(reads).unwrap(),
        calls,
        "the reported read count is the number of reads made"
    );
    (outcome, reads, sleeps)
}

fn own(id: u64, nonce: &str, verdict: &str) -> Value {
    with_id(comment(HEAD, verdict, "2026-10-06T13:46:00Z"), id, nonce)
}

#[test]
fn a_nonce_visible_on_the_first_read_costs_no_wait() {
    let listed = Some(vec![own(100, "mine", "approved")]);
    let (r, reads, sleeps) = visible_after(vec![listed], "mine");
    assert_eq!(r, Reconciled::Stable);
    assert_eq!(reads, 1);
    assert!(sleeps.is_empty(), "a successful read is never retried: {sleeps:?}");
}

#[test]
fn a_deduped_caller_is_never_made_to_wait_for_a_comment_it_never_posted() {
    let (r, reads, sleeps) = visible_after(vec![Some(vec![])], "");
    assert_eq!(r, Reconciled::Stable);
    assert_eq!(reads, 1);
    assert!(sleeps.is_empty(), "{sleeps:?}");
}

#[test]
fn a_nonce_visible_on_a_later_reread_returns_as_soon_as_it_is_listed() {
    let stale = Some(vec![]);
    let listed = Some(vec![own(100, "mine", "approved")]);
    let (r, reads, sleeps) = visible_after(vec![stale.clone(), stale, listed], "mine");
    assert_eq!(r, Reconciled::Stable);
    assert_eq!(reads, 3);
    assert_eq!(sleeps, vec![OWN_VISIBILITY_BACKOFF; 2], "one pause per re-read");
}

#[test]
fn a_rival_that_lands_meanwhile_is_arbitrated_on_the_reread_not_waited_out() {
    // Re-read 1: nothing listed yet. Re-read 2: a concurrent changes-requested
    // and our own comment are both there: changes-requested still wins.
    let both = Some(vec![
        own(100, "rival", "changes-requested"),
        own(101, "mine", "approved"),
    ]);
    let (r, reads, sleeps) = visible_after(vec![Some(vec![]), both], "mine");
    assert!(matches!(r, Reconciled::Superseded(_)), "{r:?}");
    assert_eq!(reads, 2);
    assert_eq!(sleeps, vec![OWN_VISIBILITY_BACKOFF]);
}

#[test]
fn a_nonce_never_listed_is_reported_after_exactly_the_budget() {
    let stale = Some(vec![]);
    let (r, reads, sleeps) =
        visible_after(vec![stale; usize::try_from(OWN_VISIBILITY_ATTEMPTS).unwrap() + 3], "mine");
    assert_eq!(r, Reconciled::OwnNotVisible("mine".to_string()));
    assert_eq!(reads, OWN_VISIBILITY_ATTEMPTS);
    assert_eq!(sleeps.len(), usize::try_from(OWN_VISIBILITY_ATTEMPTS - 1).unwrap());
    assert_eq!(sleeps.iter().sum::<Duration>(), OWN_VISIBILITY_MAX_ADDED_WAIT);
    assert_eq!(r.render().1, 1, "never live");
}

#[test]
fn a_failed_read_is_not_re_read_by_the_visibility_wait() {
    let (r, reads, sleeps) = visible_after(vec![None], "mine");
    assert_eq!(r, Reconciled::Unread, "a failed read keeps the reader's own #14002 retry");
    assert_eq!(reads, 1);
    assert!(sleeps.is_empty(), "{sleeps:?}");
}

#[test]
fn a_read_that_fails_after_a_stale_one_is_unread_not_re_read() {
    let (r, reads, sleeps) = visible_after(vec![Some(vec![]), None], "mine");
    assert_eq!(r, Reconciled::Unread);
    assert_eq!(reads, 2);
    assert_eq!(sleeps, vec![OWN_VISIBILITY_BACKOFF]);
}

// --- #16004: a lag that cleared inside the wait is reported, not silent ------

#[test]
fn a_comment_listed_on_the_first_read_keeps_todays_answer_byte_for_byte() {
    let listed = Some(vec![own(100, "mine", "approved")]);
    let (r, reads, _) = visible_after(vec![listed], "mine");
    assert_eq!(r.render_after_reads(reads), r.render(), "a first-read listing adds nothing");
    assert_eq!(r.render_after_reads(reads), ("LOOM-VERDICT-RECONCILE STABLE".to_string(), 0));
}

#[test]
fn a_comment_listed_only_on_a_later_read_answers_with_its_read_number() {
    let stale = Some(vec![]);
    let listed = Some(vec![own(100, "mine", "approved")]);
    let (r, reads, _) = visible_after(vec![stale.clone(), stale, listed], "mine");
    assert_eq!(reads, 3);
    assert_eq!(
        r.render_after_reads(reads),
        ("LOOM-VERDICT-RECONCILE STABLE listed-after=3".to_string(), 0),
        "the lag is the suffix; the exit code is unchanged"
    );
    assert!(
        r.render_after_reads(reads)
            .0
            .starts_with("LOOM-VERDICT-RECONCILE STABLE"),
        "post-verdict.sh's `STABLE`* arm still matches"
    );
}

#[test]
fn a_prevails_answer_carries_the_read_number_after_its_message() {
    // Re-read 1: nothing listed yet. Re-read 2: a concurrent approval and our
    // own changes-requested are both there: changes-requested prevails.
    let both = Some(vec![
        own(100, "rival", "approved"),
        own(101, "mine", "changes-requested"),
    ]);
    let (r, reads, _) =
        visible_after_as(VerdictKind::ChangesRequested, vec![Some(vec![]), both], "mine");
    assert!(matches!(r, Reconciled::Prevails(_)), "{r:?}");
    assert_eq!(reads, 2);
    let (plain, code) = r.render();
    assert_eq!(
        r.render_after_reads(reads),
        (format!("{plain} listed-after=2"), code),
        "the suffix follows the message; the exit code is unchanged"
    );
    assert_eq!(code, 0);
    assert!(
        plain.starts_with("LOOM-VERDICT-RECONCILE PREVAILS "),
        "post-verdict.sh's `PREVAILS`* arm still matches: {plain}"
    );
}

#[test]
fn only_the_quiet_answers_carry_the_read_number() {
    let loud = [
        Reconciled::Superseded("m".to_string()),
        Reconciled::Duplicate(7),
        Reconciled::Unread,
        Reconciled::OwnNotVisible("mine".to_string()),
    ];
    for r in &loud {
        let rendered = r.render_after_reads(OWN_VISIBILITY_ATTEMPTS);
        assert_eq!(rendered, r.render(), "{r:?} stays byte-identical however late the read");
        assert!(!rendered.0.contains("listed-after="), "{r:?}");
    }
    // A rival arbitrated on a re-read (#15992) is loud already: no suffix either.
    let both = Some(vec![
        own(100, "rival", "changes-requested"),
        own(101, "mine", "approved"),
    ]);
    let (r, reads, _) = visible_after(vec![Some(vec![]), both], "mine");
    assert!(matches!(r, Reconciled::Superseded(_)), "{r:?}");
    assert_eq!(reads, 2);
    assert_eq!(r.render_after_reads(reads), r.render());
}

// --- #12614: approvals against a stale read of the spec ---------------------

const STARTED: &str = "2026-10-06T13:00:00Z";

fn started() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(STARTED)
        .unwrap()
        .with_timezone(&Utc)
}

fn human(id: u64, at: &str) -> Value {
    json!({"id": id, "body": "rescoped, review against the new body", "created_at": at,
           "html_url": format!("https://example/c/{id}"),
           "user": {"login": "operator", "type": "User"}, "author_association": "OWNER"})
}

fn issue(number: u64, reviewed: &str, now_body: &str, comments: Vec<Value>) -> IssueSnapshot {
    IssueSnapshot {
        repo: None,
        number,
        expected_body_sha: Some(body_sha(reviewed)),
        body: Some(now_body.to_string()),
        comments: Some(comments),
        edits: Some(Vec::new()),
    }
}

fn gate(
    verdict: VerdictKind,
    pr_comments: &[Value],
    started_at: Option<DateTime<Utc>>,
    issues: Option<&[IssueSnapshot]>,
) -> Decision {
    let l = labels(&[]);
    let mut i = input(verdict, Some(pr_comments), Some(&l), "");
    i.review_started = started_at;
    i.issues = issues;
    decide(&i)
}

#[test]
fn human_pr_comment_after_review_start_refuses_and_names_it() {
    let c = [human(77, "2026-10-06T13:05:00Z")];
    let d = gate(VerdictKind::Approved, &c, Some(started()), Some(&[]));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("comment 77") && m.contains("operator")
            && m.contains("2026-10-06T13:05:00")),
        "{d:?}"
    );
    assert_eq!(d.render().1, EXIT_REFUSE);
}

#[test]
fn human_pr_comment_before_review_start_proceeds() {
    let c = [human(77, "2026-10-06T12:59:59Z")];
    let d = gate(VerdictKind::Approved, &c, Some(started()), Some(&[]));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn bot_and_loom_marker_comments_after_start_do_not_refuse() {
    let bot = json!({"id": 1, "body": "Judge note", "created_at": "2026-10-06T13:05:00Z",
        "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
        "author_association": "NONE"});
    // A marker comment posted through a human token is still fleet traffic.
    let lease = json!({"id": 2, "body": "<!-- loom:lease host=h sweep=s -->\nlease",
        "created_at": "2026-10-06T13:06:00Z",
        "user": {"login": "operator", "type": "User"}, "author_association": "OWNER"});
    let c = [bot, lease];
    let d = gate(VerdictKind::Approved, &c, Some(started()), Some(&[]));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

fn note(id: u64, body: &str) -> Value {
    json!({"id": id, "body": body, "created_at": "2026-10-06T13:05:00Z",
        "user": {"login": "operator", "type": "User"}, "author_association": "OWNER"})
}

fn gate_with(
    pr_comments: &[Value],
    issues: &[IssueSnapshot],
    own_sweep: Option<&str>,
    acknowledged: &[u64],
) -> Decision {
    let l = labels(&[]);
    let mut i = input(VerdictKind::Approved, Some(pr_comments), Some(&l), "");
    i.review_started = Some(started());
    i.issues = Some(issues);
    i.own_sweep = own_sweep;
    i.acknowledged = acknowledged;
    decide(&i)
}

#[test]
fn own_sweep_note_without_a_loom_marker_is_ignored() {
    let c = [note(
        9,
        "Judge progress: reviewing (sweep=step-judge-1-1792830000)",
    )];
    let d = gate_with(&c, &[], Some("step-judge-1-1792830000"), &[]);
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
    // A different sweep, or a longer id sharing the prefix, still counts.
    let d = gate_with(&c, &[], Some("step-judge-1-17928300"), &[]);
    assert!(matches!(d, Decision::Refuse(_)), "{d:?}");
    let d = gate_with(&c, &[], Some("other"), &[]);
    assert!(matches!(d, Decision::Refuse(_)), "{d:?}");
    let d = gate_with(&c, &[], None, &[]);
    assert!(matches!(d, Decision::Refuse(_)), "{d:?}");
}

#[test]
fn acknowledged_comment_is_ignored_but_others_still_refuse() {
    let c = [note(9, "ruling"), note(10, "another")];
    let d = gate_with(&c, &[], None, &[9]);
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("comment 10")
        && m.contains("--acknowledged-comment")),
        "{d:?}"
    );
    let d = gate_with(&c, &[], None, &[9, 10]);
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn acknowledged_comment_never_excuses_a_body_change() {
    let c = [note(9, "ruling")];
    let iss = [issue(7, "old", "new", vec![])];
    let d = gate_with(&c, &iss, None, &[9]);
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("issue #7's body changed")),
        "{d:?}"
    );
    // Acknowledging an issue comment id works the same way and no further.
    let iss = [issue(7, "b", "b", vec![note(11, "ruling")])];
    let d = gate_with(&[], &iss, None, &[11]);
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
    let iss = [issue(7, "old", "new", vec![note(11, "ruling")])];
    let d = gate_with(&[], &iss, None, &[11]);
    assert!(matches!(d, Decision::Refuse(_)), "{d:?}");
}

#[test]
fn linked_issue_body_change_refuses_and_names_the_issue() {
    let iss = [issue(12509, "old design", "new daemon-only design", vec![])];
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("issue #12509's body changed")),
        "{d:?}"
    );
}

#[test]
fn trailing_newline_hash_is_accepted_but_edited_body_still_refuses() {
    use sha2::{Digest, Sha256};
    let nl = hex::encode(Sha256::digest(b"same\n"));
    let mut iss = [issue(12509, "same", "same\n\n", vec![])];
    iss[0].expected_body_sha = Some(nl.clone());
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");

    iss[0].body = Some("edited".into());
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("body changed")), "{d:?}");
    // The refusal says what was hashed and shows the recipe (#13600), and —
    // since #13992 — names the hash form as a possible cause with the
    // same-dispatch retry as the first remedy, not "end without a verdict".
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("body changed")
            && m.contains("hash form is wrong")
            && m.contains("retry in this dispatch")
            && m.contains("trailing newlines trimmed")
            && m.contains("sha256sum")
            && m.contains("issues/12509")),
        "{d:?}"
    );

    // Empty body: "" and "\n" both hash-match; two newlines do not.
    iss[0].body = Some(String::new());
    iss[0].expected_body_sha = Some(hex::encode(Sha256::digest(b"\n")));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
    iss[0].expected_body_sha = Some(hex::encode(Sha256::digest(b"\n\n")));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Refuse(_)), "{d:?}");
}

#[test]
fn hash_of_a_body_that_itself_ends_in_a_newline_is_accepted() {
    use sha2::{Digest, Sha256};
    // #13992: the stored body ends in one newline, so `gh api … --jq .body |
    // sha256sum` hashes TWO trailing newlines — neither of the two forms the
    // gate accepted before #13992. That refusal dropped a finished review.
    let mut iss = [issue(13992, "spec\n", "spec\n", vec![])];
    iss[0].expected_body_sha = Some(hex::encode(Sha256::digest(b"spec\n\n")));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");

    // The raw body hash without jq's newline is accepted the same way.
    iss[0].expected_body_sha = Some(hex::encode(Sha256::digest(b"spec\n")));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");

    // CRLF body: `--jq .body` output keeps the \r, so the hash carries \r\n\n.
    iss[0].body = Some("spec\r\n".into());
    iss[0].expected_body_sha = Some(hex::encode(Sha256::digest(b"spec\r\n\n")));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");

    // Uppercase hex is accepted for the double-newline form too.
    iss[0].body = Some("spec\n".into());
    iss[0].expected_body_sha = Some(hex::encode(Sha256::digest(b"spec\n\n")).to_ascii_uppercase());
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");

    // A genuinely different body still refuses every form of the old body's hash.
    iss[0].body = Some("edited\n".into());
    for hash in [
        &hex::encode(Sha256::digest(b"spec\n\n"))[..],
        &hex::encode(Sha256::digest(b"spec\n")),
        &hex::encode(Sha256::digest(b"spec")),
    ] {
        iss[0].expected_body_sha = Some(hash.to_string());
        let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
        assert!(
            matches!(&d, Decision::Refuse(m) if m.contains("body changed")),
            "{hash} of the old body must refuse: {d:?}"
        );
    }
}

#[test]
fn unchanged_issue_body_proceeds() {
    let iss = [issue(12509, "same\n", "same", vec![])];
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn same_user_ci_flake_note_does_not_refuse_an_approval() {
    let mut note = human(8, "2026-10-06T13:30:00Z");
    note["body"] = json!("CI flake rerun: `t` failed on `job`.\n<!-- loom:ci-flake-note -->");
    let d = gate(VerdictKind::Approved, &[note], Some(started()), Some(&[]));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
    let bare = human(9, "2026-10-06T13:30:00Z");
    let d = gate(VerdictKind::Approved, &[bare], Some(started()), Some(&[]));
    assert!(matches!(d, Decision::Refuse(_)), "a marker-less comment still refuses: {d:?}");
}

#[test]
fn human_issue_comment_after_start_refuses() {
    let iss = [issue(9, "b", "b", vec![human(5, "2026-10-06T13:30:00Z")])];
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("issue #9") && m.contains("comment 5")),
        "{d:?}"
    );
}

#[test]
fn unread_linked_issue_fails_closed_on_approval() {
    let unread = [IssueSnapshot {
        repo: None,
        number: 3,
        expected_body_sha: None,
        body: None,
        comments: None,
        edits: None,
    }];
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&unread));
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("issue #3")), "{d:?}");
    let d = gate(VerdictKind::Approved, &[], Some(started()), None);
    assert!(matches!(d, Decision::Refuse(_)), "undetermined issues never pass");
}

#[test]
fn changes_requested_is_never_refused_by_the_stale_read_check() {
    let c = [human(77, "2026-10-06T13:05:00Z")];
    let iss = [issue(1, "old", "new", vec![])];
    let d = gate(VerdictKind::ChangesRequested, &c, Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn approval_without_a_resolvable_start_is_refused() {
    let d = gate(VerdictKind::Approved, &[], None, Some(&[]));
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("no review start")), "{d:?}");
    let d = gate(VerdictKind::ChangesRequested, &[], None, None);
    assert!(matches!(d, Decision::Proceed(_)), "changes-requested stays ungated: {d:?}");
}

#[test]
fn dispatch_epoch_is_read_from_the_step_sweep_id() {
    let t = |s: &str| dispatch_epoch(s).map(|d| d.timestamp());
    assert_eq!(t("step-judge-12512-1792184656"), Some(1_792_184_656));
    assert_eq!(t("step-judge-12512-1792184656-r2"), Some(1_792_184_656));
    assert_eq!(t("sweep-issue-12512-1792184656"), None);
    // An in-session orchestrator run id must never be read as a dispatch time (#13222).
    assert_eq!(t("sweep-20261027T183521Z-75446-0a9c5bc7"), None);
    assert_eq!(t("step-judge-12512"), None);
    assert_eq!(t(""), None);
}

#[test]
fn the_agent_can_only_move_the_start_earlier() {
    let early = "2026-10-06T13:00:00Z".parse().unwrap();
    let late = "2026-10-06T13:20:00Z".parse().unwrap();
    assert_eq!(resolve_start(Some(late), Some(early)), Some(early));
    assert_eq!(resolve_start(Some(early), Some(late)), Some(early));
    assert_eq!(resolve_start(Some(late), None), Some(late));
    assert_eq!(resolve_start(None, Some(early)), Some(early));
    assert_eq!(resolve_start(None, None), None);
}

#[test]
fn lease_start_takes_the_newest_live_judge_lease() {
    let lease = |id: u64, role: &str, at: &str| {
        json!({"id": id, "created_at": at,
               "body": format!("<!-- loom:pr-lease role={role} host=h sweep=s -->")})
    };
    let released = json!({"id": 3, "created_at": "2026-10-06T14:00:00Z",
        "body": "<!-- loom:pr-lease-released role=judge host=h sweep=s -->"});
    let c = [
        lease(1, "judge", "2026-10-06T12:00:00Z"),
        lease(2, "judge", "2026-10-06T13:00:00Z"),
        lease(4, "doctor", "2026-10-06T13:30:00Z"),
        released,
    ];
    assert_eq!(
        lease_start(&c).map(|d| d.to_rfc3339()),
        Some("2026-10-06T13:00:00+00:00".to_string())
    );
    assert_eq!(lease_start(&[]), None);
}

/// PR #12512 / issue #12509: dispatch at T, body rescoped at T+8s, operator
/// comment at T+16s, approval at T+5min with the agent reporting a start
/// after both events.
#[test]
fn replays_the_12512_timeline() {
    let dispatch: DateTime<Utc> = "2026-10-16T21:04:16Z".parse().unwrap();
    let agent: DateTime<Utc> = "2026-10-16T21:05:20Z".parse().unwrap();
    let started = resolve_start(Some(agent), Some(dispatch));
    assert_eq!(started, Some(dispatch));
    let pr_comments = [human(77, "2026-10-16T21:04:32Z")];
    let iss = [IssueSnapshot {
        repo: None,
        number: 12509,
        expected_body_sha: None,
        body: Some("new".into()),
        comments: Some(vec![]),
        edits: Some(vec![BodyEdit {
            at: "2026-10-16T21:04:24Z".parse().unwrap(),
            editor: "operator".into(),
            bot: false,
        }]),
    }];
    let d = gate(VerdictKind::Approved, &pr_comments, started, Some(&iss));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("comment 77") && m.contains("issue #12509's body was edited by operator")),
        "{d:?}"
    );
}

#[test]
fn bot_body_edits_and_edits_before_the_start_do_not_refuse() {
    let edit = |at: &str, bot: bool| BodyEdit {
        at: at.parse().unwrap(),
        editor: "x".into(),
        bot,
    };
    let mut iss = issue(1, "b", "b", vec![]);
    iss.edits = Some(vec![
        edit("2026-10-06T13:05:00Z", true),
        edit("2026-10-06T11:00:00Z", false),
    ]);
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
}

#[test]
fn unread_edit_history_fails_closed() {
    let mut iss = issue(1, "b", "b", vec![]);
    iss.edits = None;
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("issue #1")), "{d:?}");
}

#[test]
fn closing_issues_parses_keywords() {
    assert_eq!(
        closing_issues("Closes #12\nfixes: #3, Resolved #12"),
        vec![
            IssueRef {
                repo: None,
                number: 3
            },
            IssueRef {
                repo: None,
                number: 12
            }
        ]
    );
    assert!(closing_issues("see #5").is_empty());
}

#[test]
fn part_of_and_contributes_to_are_linked_like_closes() {
    let r = |number: u64| IssueRef { repo: None, number };
    assert_eq!(closing_issues("Part of #5"), vec![r(5)]);
    assert_eq!(
        closing_issues("part   of #99, Contributes to #7\nCloses #5"),
        vec![r(5), r(7), r(99)]
    );
}

/// #16539: a link may name another repository's issue, `OWNER/REPO#N`.
#[test]
fn qualified_links_name_another_repository() {
    let local = |number: u64| IssueRef { repo: None, number };
    let foreign = |repo: &str, number: u64| IssueRef {
        repo: Some(repo.to_string()),
        number,
    };
    // Only the explicit "Part of" link identifies the tracked issue.
    let body = "Tracked as 2AMLogic/loom#16495 (child of 2AMLogic/loom#16466; ...)\n\nPart of 2AMLogic/loom#16495";
    assert_eq!(closing_issues(body), vec![foreign("2AMLogic/loom", 16495)]);
    // Every closing / contribution phrase takes the qualified form.
    assert_eq!(closing_issues("Closes org/repo#12"), vec![foreign("org/repo", 12)]);
    assert_eq!(
        closing_issues("fixes: org/repo.name_1-x#3"),
        vec![foreign("org/repo.name_1-x", 3)]
    );
    assert_eq!(closing_issues("Resolves ORG/REPO#7"), vec![foreign("ORG/REPO", 7)]);
    assert_eq!(closing_issues("Contributes to org/repo#9"), vec![foreign("org/repo", 9)]);
    // Bare and qualified links are different targets even at one number, in
    // the PR's repository and out of it; the PR's own sorts first.
    assert_eq!(
        closing_issues("Part of #42 and Part of org/other#42"),
        vec![local(42), foreign("org/other", 42)]
    );
    // Duplicates collapse by repository, case-insensitive as GitHub is, and
    // number; the first spelling is the one kept.
    assert_eq!(
        closing_issues("Part of Org/Repo#5, part of org/repo#5\nCloses #5, Part of #5"),
        vec![local(5), foreign("Org/Repo", 5)]
    );
    assert_eq!(
        closing_issues("Part of org/a#3, Part of org/b#3, Part of org/a#1"),
        vec![
            foreign("org/a", 1),
            foreign("org/a", 3),
            foreign("org/b", 3)
        ]
    );
    // A mention without a recognized keyword is not a link. The keyword
    // reaches only its own target.
    assert!(closing_issues("Tracked as org/repo#12").is_empty());
    assert!(closing_issues("See https://github.com/org/repo/issues/12").is_empty());
    assert_eq!(closing_issues("Closes org/repo#12, org/repo#13"), vec![foreign("org/repo", 12)]);
    // Nothing after the keyword's whitespace but a repository-less number: the
    // bare form keeps its meaning, a stray slash does not become a repository.
    assert_eq!(closing_issues("Closes #12"), vec![local(12)]);
    assert!(closing_issues("Closes /repo#12").is_empty());
    assert!(closing_issues("Closes org/#12").is_empty());
}

#[test]
fn full_issue_urls_keep_linkage_kind_and_require_a_github_context() {
    let body =
        "Part of Acme/Widgets#42\n**Closes:** https://github.com/acme/widgets/issues/42.\n\n\
                Part of https://github.com/acme/widgets/issues/43";
    let issue = |number| IssueRef {
        repo: Some("Acme/Widgets".to_string()),
        number,
    };
    assert_eq!(
        declared_links(body, true),
        vec![
            (issue(42), LinkageKind::Closes),
            (issue(43), LinkageKind::PartOf)
        ]
    );
    assert_eq!(declared_links(body, false), vec![(issue(42), LinkageKind::PartOf)]);
    for body in [
        "Closes https://forge.example/acme/widgets/issues/42",
        "Closes https://github.com/acme/widgets/pull/42",
        "Closes https://github.com/acme/widgets/issues/42/edit",
        "Closes https://github.com/acme/widgets/issues/42.json",
    ] {
        assert!(closing_issues(body).is_empty(), "{body:?}");
    }
}

#[test]
fn issue_links_in_markdown_code_are_examples() {
    let body = r#"`Part of owner/upstream#1` beside a real Part of owner/upstream#42.

```text
Closes owner/upstream#2
```

~~~~
```
Fixes owner/upstream#3
~~~~

A multiline ``span with a literal ` and
Closes owner/upstream#4``.

> Closes #5
"#;
    assert_eq!(
        closing_issues(body),
        vec![
            IssueRef {
                repo: None,
                number: 5
            },
            IssueRef {
                repo: Some("owner/upstream".to_string()),
                number: 42,
            },
        ]
    );
}

#[test]
fn invalid_repository_names_do_not_identify_linked_issues() {
    for slug in ["-owner/repo", ".owner/repo", "owner/-repo", "owner/.."] {
        assert!(closing_issues(&format!("Part of {slug}#42")).is_empty(), "{slug}");
        assert!(parse_issue_body_sha(&format!("{slug}#42=h")).is_err(), "{slug}");
    }
}

#[test]
fn issue_body_sha_keys_are_bare_or_qualified() {
    let local = |number: u64| IssueRef { repo: None, number };
    let foreign = |repo: &str, number: u64| IssueRef {
        repo: Some(repo.to_string()),
        number,
    };
    let ok = |arg: &str| parse_issue_body_sha(arg).map(|(r, h)| (r, h.to_string()));
    assert_eq!(ok("16495=abc"), Ok((local(16495), "abc".to_string())));
    assert_eq!(ok("#16495=abc"), Ok((local(16495), "abc".to_string())));
    assert_eq!(ok(" 7 = ABC "), Ok((local(7), "ABC".to_string())));
    assert_eq!(
        ok("2AMLogic/loom#16495=70394961b4b5e32a"),
        Ok((foreign("2AMLogic/loom", 16495), "70394961b4b5e32a".to_string()))
    );
    assert_eq!(
        ok("org/repo.name_1-x#3=h"),
        Ok((foreign("org/repo.name_1-x", 3), "h".to_string()))
    );
    // A qualified key is exactly one repository slug and an issue number. The
    // hash itself is not validated here: one that matches nothing refuses.
    for bad in [
        "2AMLogic/loom#16495",
        "a/b/c#5=h",
        "a#5=h",
        "/b#5=h",
        "a/#5=h",
        "a/b#x=h",
        "a/b#h",
        "a b/c#5=h",
        "=h",
        "",
        "a/b#-5=h",
        "a b#5=h",
        "a/b/#5=h",
    ] {
        let err = parse_issue_body_sha(bad).expect_err(bad);
        assert!(
            err.contains("must be N=HASH or OWNER/REPO#N=HASH")
                && err.contains(&format!("{bad:?}")),
            "{bad:?}: {err}"
        );
    }
    // A qualified reference to the PR's own repository is the bare form.
    let r = parse_issue_body_sha("Owner/Repo#5=h").unwrap().0;
    assert_eq!(r.in_pr_repo("owner/repo"), local(5));
    assert_eq!(
        parse_issue_body_sha("org/other#5=h")
            .unwrap()
            .0
            .in_pr_repo("owner/repo"),
        foreign("org/other", 5)
    );
}

/// #16539: one snapshot per (repository, number), whichever way it was named.
#[test]
fn linked_targets_merge_links_and_hash_keys_by_repository_and_number() {
    let local = |number: u64| IssueRef { repo: None, number };
    let foreign = |repo: &str, number: u64| IssueRef {
        repo: Some(repo.to_string()),
        number,
    };
    let sha = |arg: &str| parse_issue_body_sha(arg).unwrap();
    let pr_repo = "owner/repo";
    let targets = |body, hashes: &[_]| linked_targets(body, hashes, pr_repo, true);

    // The live shape: a foreign-only link, no hash — still a target.
    let body = "Tracked as 2AMLogic/loom#16495\n\nPart of 2AMLogic/loom#16495";
    assert_eq!(targets(body, &[]), vec![(foreign("2AMLogic/loom", 16495), None)]);
    // The same with the qualified hash the Judge read: one snapshot, hash attached.
    let hashes = [sha("2AMLogic/loom#16495=abc")];
    assert_eq!(
        targets(body, &hashes),
        vec![(foreign("2AMLogic/loom", 16495), Some("abc".to_string()))]
    );
    // Local and foreign issue 42 are two independent targets; a bare hash key
    // resolves to the local one.
    let hashes = [sha("42=local-hash")];
    assert_eq!(
        targets("Part of #42\nPart of org/upstream#42", &hashes),
        vec![
            (local(42), Some("local-hash".to_string())),
            (foreign("org/upstream", 42), None)
        ]
    );
    // A hash-only reference still names a target, with nothing else linked.
    assert_eq!(
        targets("no links here", &[sha("org/upstream#42=abc")]),
        vec![(foreign("org/upstream", 42), Some("abc".to_string()))]
    );
    assert_eq!(targets("", &[sha("42=abc")]), vec![(local(42), Some("abc".to_string()))]);
    // The same target in a link and a flag — bare or self-qualified, any case —
    // is one snapshot, and the flag's hash rides on it.
    let body = "Closes #5\nPart of Owner/Repo#5\nContributes to owner/REPO#5";
    for key in ["5=abc", "#5=abc", "Owner/Repo#5=abc", "owner/repo#5=abc"] {
        assert_eq!(targets(body, &[sha(key)]), vec![(local(5), Some("abc".to_string()))], "{key}");
    }
    // A repository that merely looks like the PR's is another one.
    assert_eq!(targets("Part of owner/repo-x#5", &[]), vec![(foreign("owner/repo-x", 5), None)]);
    assert_eq!(targets(body, &[]), vec![(local(5), None)]);
    let hashes = [sha("org/upstream#5=u"), sha("ORG/Upstream#5=u")];
    assert_eq!(
        targets("Part of #5\nPart of org/upstream#5", &hashes),
        vec![
            (local(5), None),
            (foreign("org/upstream", 5), Some("u".to_string()))
        ]
    );
    assert!(targets("", &[]).is_empty());
}

/// #16539: an issue in another repository is refused by name, repository
/// included, and a local one keeps its bare `#N` wording.
#[test]
fn a_foreign_issue_is_refused_by_repository_and_number() {
    let foreign = || IssueSnapshot {
        repo: Some("2AMLogic/loom".to_string()),
        number: 16495,
        expected_body_sha: None,
        body: Some("the reviewed design".to_string()),
        comments: Some(vec![]),
        edits: Some(vec![]),
    };
    let name = "2AMLogic/loom#16495";
    // Unreadable body: fail closed, naming the repository.
    let mut iss = foreign();
    iss.body = None;
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains(&format!("issue {name}'s body, edit history or comments could not be read"))),
        "{d:?}"
    );
    // Unreadable edit history, in the other repository alone.
    let mut iss = foreign();
    iss.edits = None;
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains(&format!("issue {name}'s body, edit history"))),
        "{d:?}"
    );
    // A hash the body no longer matches: the recipe names that repository.
    let mut iss = foreign();
    iss.expected_body_sha = Some(body_sha("the design as reviewed"));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains(&format!("issue {name}'s body changed"))
            && m.contains("api repos/2AMLogic/loom/issues/16495 --jq .body")),
        "{d:?}"
    );
    // A matching hash and a clean review proceed.
    let mut iss = foreign();
    iss.expected_body_sha = Some(body_sha("the reviewed design"));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
    // A human edit after the start, named by repository and number.
    let mut iss = foreign();
    iss.edits = Some(vec![BodyEdit {
        at: "2026-10-06T13:05:00Z".parse().unwrap(),
        editor: "operator".into(),
        bot: false,
    }]);
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains(&format!("issue {name}'s body was edited by operator"))),
        "{d:?}"
    );
    // An unacknowledged trusted human comment on the foreign issue.
    let mut iss = foreign();
    iss.comments = Some(vec![human(4242, "2026-10-06T13:05:00Z")]);
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[iss]));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains(&format!("a human comment landed on issue {name}"))),
        "{d:?}"
    );
    // A clean local issue beside it is not what refused, and alone reads as
    // the bare `#N` it always did.
    let iss = [issue(16495, "b", "b", vec![]), foreign()];
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&iss));
    assert!(matches!(d, Decision::Proceed(_)), "{d:?}");
    let mut local = issue(16495, "old", "new", vec![]);
    local.expected_body_sha = Some(body_sha("old"));
    let d = gate(VerdictKind::Approved, &[], Some(started()), Some(&[local]));
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("issue #16495's body changed")
            && m.contains("api repos/OWNER/REPO/issues/16495 --jq .body")
            && !m.contains("loom#")),
        "{d:?}"
    );
}

// --- #16709: a same-head approval from another known runtime ---------------

fn attributed(c: Value, runtime: &str, session: &str) -> Value {
    let mut c = c;
    let body = format!(
        "{}\n<!-- loom:verdict-runtime runtime={runtime} session={session} -->",
        c["body"].as_str().unwrap()
    );
    c["body"] = json!(body);
    c
}

#[test]
fn an_approval_from_another_runtime_is_not_deduped() {
    let l = labels(&["loom:review-requested"]);
    let fresh = [attributed(
        comment(HEAD, "approved", "2026-10-06T13:44:00Z"),
        "claude",
        "step-judge-7-1",
    )];
    let mut i = input(VerdictKind::Approved, Some(&fresh), Some(&l), "");
    i.own_runtime = Some("codex");
    let d = decide(&i);
    assert!(matches!(&d, Decision::Proceed(m) if m.contains("independent review")), "{d:?}");
}

#[test]
fn first_bound_review_of_a_waiting_hold_can_follow_a_recent_legacy_approval() {
    let l = labels(&["loom:blocked", "loom:pr", "loom:reviewing"]);
    let session = "step-judge-7-2";
    let records = [
        comment(HEAD, "approved", "2026-10-06T13:44:00Z"),
        json!({"body":format!("<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->")}),
        json!({"id":3, "user":{"type":"Bot"}, "body":format!("<!-- loom:pr-lease role=judge host=h sweep={session} step=judge runtime=codex -->")}),
    ];
    let mut i = input(VerdictKind::Approved, Some(&records), Some(&l), "");
    i.own_sweep = Some(session);
    i.own_runtime = Some("codex");
    assert!(matches!(decide(&i), Decision::Proceed(_)));
    i.own_sweep = Some("unbound");
    assert!(matches!(decide(&i), Decision::Dedupe(_)));
}

#[test]
fn the_pre_16709_dedupe_holds_whenever_either_runtime_is_unknown_or_equal() {
    let l = labels(&["loom:review-requested"]);
    let claude = [attributed(
        comment(HEAD, "approved", "2026-10-06T13:44:00Z"),
        "claude",
        "step-judge-7-1",
    )];
    let legacy = [comment(HEAD, "approved", "2026-10-06T13:44:00Z")];
    let unknown = [attributed(
        comment(HEAD, "approved", "2026-10-06T13:44:00Z"),
        "unknown",
        "step-judge-7-1",
    )];
    for (comments, own) in [
        (&claude[..], Some("claude")),
        (&claude[..], None),
        (&legacy[..], Some("codex")),
        (&unknown[..], Some("codex")),
    ] {
        let mut i = input(VerdictKind::Approved, Some(comments), Some(&l), "");
        i.own_runtime = own;
        let d = decide(&i);
        assert!(matches!(d, Decision::Dedupe(_)), "{own:?}: {d:?}");
    }
    // Changes-requested keeps its dedupe across runtimes: it needs no second review.
    let cr = [attributed(
        comment(HEAD, "changes-requested", "2026-10-06T13:44:00Z"),
        "claude",
        "step-judge-7-1",
    )];
    let mut i = input(VerdictKind::ChangesRequested, Some(&cr), Some(&l), "");
    i.own_runtime = Some("codex");
    assert!(matches!(decide(&i), Decision::Dedupe(_)));
}

#[test]
fn a_concurrent_approval_from_another_runtime_is_never_withdrawn() {
    let both = vec![
        with_id(
            attributed(
                comment(HEAD, "approved", "2026-10-06T13:46:00Z"),
                "claude",
                "step-judge-7-1",
            ),
            100,
            "host-a",
        ),
        with_id(
            attributed(
                comment(HEAD, "approved", "2026-10-06T13:46:01Z"),
                "codex",
                "step-judge-7-2",
            ),
            101,
            "host-b",
        ),
    ];
    assert_eq!(
        reconcile(VerdictKind::Approved, HEAD, 0, 0, "host-b", Some(&both), || None),
        Reconciled::Stable
    );
    // The same two on one runtime still arbitrate by lowest id.
    let same: Vec<Value> = both
        .iter()
        .map(|c| {
            let b = c["body"]
                .as_str()
                .unwrap()
                .replace("runtime=codex", "runtime=claude");
            let mut c = c.clone();
            c["body"] = json!(b);
            c
        })
        .collect();
    assert_eq!(
        reconcile(VerdictKind::Approved, HEAD, 0, 0, "host-b", Some(&same), || None),
        Reconciled::Duplicate(101)
    );
}
