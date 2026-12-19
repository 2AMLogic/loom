//! #17488: the independent second review of a protected hold, end to end
//! through `lease pr release` and `lease pr reap`. A PR approved by one
//! runtime and held waiting at that head wears the same labels after a
//! second-runtime Judge whether it approved or not, so the release asks the
//! two-runtime proof what the pass still owed: a confirmed miss is recorded
//! and holds the PR like any no-verdict pass, a delivery is not, a pass the
//! session never reached leaves only its reason, and evidence that cannot be
//! read records nothing.

use super::*;

const OTHER_HEAD: &str = "4444444444444444444444444444444444444444";

const GREEN: &str = r#"{"total_count":1,"check_runs":[{"name":"lint","status":"completed","conclusion":"success","completed_at":"2026-12-18T10:00:00Z"}]}"#;

const FIRST: &str = "step-judge-7-100";
const SECOND: &str = "step-judge-7-200";

/// A trusted comment row, as the forge lists it.
fn comment(id: u64, body: &str) -> String {
    let mut row = serde_json::json!({
        "id": id,
        "updated_at": stamp(Utc::now()),
        "body": body,
    })
    .to_string();
    row.pop();
    format!("{row},{AUTHOR}}}\n")
}

/// The first runtime's dispatch record: its lease, released after its review.
fn first_dispatch(id: u64) -> String {
    comment(
        id,
        &format!(
            "<!-- loom:pr-lease-released role=judge host=host-a sweep={FIRST} step=judge \
             runtime=claude -->\nPR #77's lease."
        ),
    )
}

/// A verdict comment as `post-verdict.sh` posts it.
fn approval(id: u64, sha: &str, runtime: &str, session: &str) -> String {
    comment(
        id,
        &format!(
            "reviewed.\n<!-- loom:verdict-nonce=n{id} -->\n<!-- loom:verdict-runtime runtime={runtime} \
             session={session} -->\n<!-- loom:verdict-sha sha={sha} verdict=approved -->"
        ),
    )
}

/// Champion's protected hold, waiting at `sha`.
fn waiting_hold(id: u64, sha: &str) -> String {
    comment(
        id,
        &format!(
            "<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={sha} -->\n<!-- \
             champion:protected-merge state=waiting head={sha} -->"
        ),
    )
}

/// A second review's earlier no-verdict record at `HEAD`.
fn earlier_miss(id: u64, extra: &str) -> String {
    comment(
        id,
        &format!(
            "<!-- loom:pr-lease-released role=judge host=host-z sweep=step-judge-7-1{id} \
             step=judge runtime=codex head={HEAD} verdict=none labels=blocked,pr review=second{extra} \
             -->\nreaped."
        ),
    )
}

/// A held approval at `head` with the reported thread size.
fn held_state(dir: &Path, head: &str, comments: usize) {
    fs::write(
        dir.join("pull"),
        format!(
            r#"{{"state":"open","head":"{head}","labels":["loom:blocked","loom:pr","loom:reviewing"]}}"#
        ),
    )
    .unwrap();
    fs::write(dir.join("pullcomments"), comments.to_string()).unwrap();
    fs::write(dir.join("checks"), GREEN).unwrap();
}

/// A held approval at `HEAD`, claimed by the second-runtime Judge `who`, with
/// `rows` beside its live lease and the PR reporting `comments` comments.
fn held_pr(dir: &Path, who: &Identity, rows: String, comments: usize) {
    held_state(dir, HEAD, comments);
    let own = comment(4, &who.lease_marker_at(Some(HEAD)));
    fs::write(dir.join("rows"), rows + &own).unwrap();
}

fn second_judge() -> Identity {
    Identity {
        role: Role::Judge,
        host: "host-b".into(),
        sweep: SECOND.into(),
        step: Some(StepRole::Judge),
        runtime: Some("codex".into()),
    }
}

/// The thread a second-runtime Judge finds: the first runtime's record and
/// approval, Champion's hold waiting at the head.
fn owed_thread() -> String {
    first_dispatch(1) + &approval(2, HEAD, "claude", FIRST) + &waiting_hold(3, HEAD)
}

const THREAD: usize = 3;

/// Whether a later Judge on another host is held by the backstop.
fn next_judge_held(dir: &Path) -> bool {
    match ctx(dir, on("host-c", "run-3")).claim() {
        EXIT_HELD => false,
        backstop::EXIT_BACKSTOP => true,
        code => panic!("unexpected next Judge claim exit {code}"),
    }
}

const HEAD_SHA: &str = "3333333333333333333333333333333333333333";
const RECORD: &str =
    "head=3333333333333333333333333333333333333333 verdict=none labels=blocked,pr review=second";

/// A second-runtime Judge that ran and released without a verdict is a
/// confirmed miss: the record is on its released lease and holds the PR.
#[test]
fn a_second_review_that_ran_and_released_without_a_verdict_is_recorded() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    held_pr(dir.path(), &second_judge(), owed_thread(), THREAD + 1);
    assert_eq!(ctx(dir.path(), second_judge()).release(None, None, None), EXIT_HELD);

    let patch = patched(dir.path());
    assert!(
        patch.contains(&format!("sweep={SECOND} step=judge runtime=codex {RECORD} -->")),
        "{patch}"
    );
    assert!(patch.contains("was released"), "{patch}");
    assert!(next_judge_held(dir.path()), "one miss holds the PR an hour");
}

/// The same pass when the role runner ended it: reaped with its reason.
#[test]
fn a_reaped_second_review_records_the_reason_with_the_miss() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    held_pr(dir.path(), &second_judge(), owed_thread(), THREAD + 1);
    assert_eq!(ctx(dir.path(), second_judge()).reap("exited", None, None), EXIT_HELD);

    let patch = patched(dir.path());
    assert!(
        patch.contains(&format!(
            "head={HEAD_SHA} verdict=none labels=blocked,pr reaped=exited review=second -->"
        )),
        "{patch}"
    );
    assert!(patch.contains("was reaped"), "{patch}");
    assert!(next_judge_held(dir.path()));
}

/// A pre-claimed Judge whose launch failed or whose admission probe stopped
/// it reviewed nothing. The released lease preserves the actual reason, and
/// the next eligible Judge can claim immediately.
#[test]
fn a_second_review_the_session_never_reached_leaves_its_reason_and_no_hold() {
    use crate::pr_lease_reap::{
        REASON_ALREADY_JUDGED, REASON_CLAIMED, REASON_PROBE_FAILED, REASON_SPAWN_FAILED,
    };

    for (reason, token) in [
        (REASON_PROBE_FAILED, "probefailed"),
        (REASON_SPAWN_FAILED, "spawnfailed"),
        (REASON_ALREADY_JUDGED, "alreadyjudged"),
        (REASON_CLAIMED, "claimed"),
        ("frozen", "frozen"),
        ("closed", "closed"),
        ("target_is_issue", "targetisissue"),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        held_pr(dir.path(), &second_judge(), owed_thread(), THREAD + 1);
        assert_eq!(ctx(dir.path(), second_judge()).reap(reason, None, None), EXIT_HELD);

        let patch = patched(dir.path());
        assert!(
            patch.contains(&format!("sweep={SECOND} step=judge runtime=codex reaped={token} -->")),
            "{patch}"
        );
        assert!(!patch.contains("verdict=none"), "{patch}");
        assert!(!next_judge_held(dir.path()), "{reason}: a pass that never ran arms nothing");
    }
}

/// The first runtime's approval alone never settles the pass, and neither
/// does an unbound or untrusted approval; a trusted, bound approval of
/// this very session does.
#[test]
fn only_this_sessions_bound_approval_settles_the_pass() {
    // An approval attributed to a session no dispatch record names.
    let unbound = owed_thread() + &approval(6, HEAD, "codex", "step-judge-7-201");
    // This session's approval, after the lease the daemon pre-claimed for it.
    let delivered = owed_thread() + &approval(6, HEAD, "codex", SECOND);
    // A session that claims two runtimes is rejected by the proof.
    let conflicted = delivered.clone() + &approval(7, HEAD, "opencode", SECOND);
    // An outsider claiming the correct runtime and session cannot settle it.
    let forged = owed_thread()
        + &approval(6, HEAD, "codex", SECOND).replace(
            AUTHOR,
            r#""user":{"login":"outsider","type":"User"},"author_association":"CONTRIBUTOR""#,
        );
    for (rows, comments, recorded) in [
        (owed_thread(), THREAD + 1, true),
        (unbound, THREAD + 2, true),
        (forged, THREAD + 2, true),
        (delivered, THREAD + 2, false),
        (conflicted, THREAD + 3, true),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        held_pr(dir.path(), &second_judge(), rows, comments);
        assert_eq!(ctx(dir.path(), second_judge()).release(None, None, None), EXIT_HELD);
        assert_eq!(patched(dir.path()).contains("verdict=none"), recorded);
        assert_eq!(next_judge_held(dir.path()), recorded);
    }
}

/// A thread that is not whole is no evidence: a listing shorter than the
/// PR's comment count records nothing and holds nobody.
#[test]
fn an_incomplete_thread_records_no_miss() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    held_pr(dir.path(), &second_judge(), owed_thread(), THREAD + 9);
    assert_eq!(ctx(dir.path(), second_judge()).release(None, None, None), EXIT_HELD);
    assert!(!patched(dir.path()).contains("verdict=none"), "{}", patched(dir.path()));
    assert!(!next_judge_held(dir.path()));
}

/// The pull count is unavailable. The issue count must confirm completeness
/// before a missing approval is treated as a miss; the fallback can also
/// prove a complete thread when the pull object omitted its count.
#[test]
fn a_second_review_uses_the_issue_count_when_the_pull_count_is_unreadable() {
    for (issue_count, recorded) in [
        (None, false),
        (Some("null"), false),
        (Some("5"), false),
        (Some("4"), true),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        held_pr(dir.path(), &second_judge(), owed_thread(), THREAD + 1);
        fs::remove_file(dir.path().join("pullcomments")).unwrap();
        if let Some(count) = issue_count {
            fs::write(dir.path().join("issuecomments"), count).unwrap();
        }
        assert_eq!(ctx(dir.path(), second_judge()).release(None, None, None), EXIT_HELD);
        assert_eq!(patched(dir.path()).contains("verdict=none"), recorded, "{issue_count:?}");
        assert_eq!(next_judge_held(dir.path()), recorded, "{issue_count:?}");
    }
}

/// Both re-attaching and reacquiring an expired lease preserve the assigned
/// head. A later protected hold cannot be charged by this dispatch.
#[test]
fn a_late_second_review_cannot_charge_a_newly_held_head() {
    for (reaped, expired) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        held_state(dir.path(), HEAD, THREAD);
        fs::write(dir.path().join("rows"), owed_thread()).unwrap();
        let judge = second_judge();
        let claimant = ctx(dir.path(), judge.clone());
        assert_eq!(claimant.claim(), EXIT_HELD);
        assert_eq!(posted(dir.path()), vec![judge.lease_marker_at(Some(HEAD))]);

        let rows = if expired {
            owed_thread()
                + &row_at(
                    500,
                    Utc::now() - ttl() - chrono::Duration::seconds(1),
                    &judge.lease_marker_at(Some(HEAD)),
                )
        } else {
            fs::read_to_string(dir.path().join("rows")).unwrap()
        };
        let new_first = "step-judge-7-300";
        let new_thread = first_dispatch(501).replace(FIRST, new_first)
            + &approval(502, OTHER_HEAD, "claude", new_first)
            + &waiting_hold(503, OTHER_HEAD);
        fs::write(dir.path().join("rows"), rows + &new_thread).unwrap();
        fs::write(dir.path().join("next"), "504").unwrap();
        held_state(dir.path(), OTHER_HEAD, THREAD * 2 + 1);
        assert_eq!(claimant.claim(), EXIT_HELD);
        refresh_comment_count(dir.path());
        let rows = claimant.gh.read_rows(77, &claimant.policy).unwrap();
        let live_id = if expired { 504 } else { 500 };
        let live = rows.iter().find(|row| row.id == live_id).unwrap();
        assert_eq!(lease_head(&live.body).as_deref(), Some(HEAD));
        assert_eq!(
            lease_head(&lease_body(&judge, 77, Some(Utc::now()), Some(HEAD))).as_deref(),
            Some(HEAD)
        );
        // The proof really is owed at the new head. Only the lease's pin
        // prevents this pass from being charged to it.
        assert_eq!(
            claimant.gh.second_review_debt(
                77,
                &claimant.policy,
                OTHER_HEAD,
                &Reviewer {
                    session: SECOND,
                    runtime: Some("codex"),
                },
            ),
            SecondReviewDebt::Wanted
        );

        let end = if reaped {
            claimant.reap("exited", None, None)
        } else {
            claimant.release(None, None, None)
        };
        assert_eq!(end, EXIT_HELD);
        assert!(!patched(dir.path()).contains("verdict=none"), "{}", patched(dir.path()));
        assert!(!next_judge_held(dir.path()));
    }
}

/// A legacy pre-claim without a head cannot establish which head the Judge
/// attempted. It releases normally and does not charge a second-review miss.
#[test]
fn an_unbound_second_review_lease_cannot_charge_a_miss() {
    for reaped in [false, true] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let judge = second_judge();
        held_state(dir.path(), HEAD, THREAD + 1);
        fs::write(dir.path().join("rows"), owed_thread() + &comment(4, &judge.lease_marker()))
            .unwrap();
        let claimant = ctx(dir.path(), judge);
        let end = if reaped {
            claimant.reap("exited", None, None)
        } else {
            claimant.release(None, None, None)
        };
        assert_eq!(end, EXIT_HELD);
        assert!(!patched(dir.path()).contains("verdict=none"));
        assert!(!next_judge_held(dir.path()));
    }
}

/// Nothing is owed at a head the hold does not wait at: a pushed head
/// follows its own path and records no miss at the new one.
#[test]
fn a_hold_waiting_at_another_head_records_nothing() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    held_pr(
        dir.path(),
        &second_judge(),
        first_dispatch(1) + &approval(2, HEAD, "claude", FIRST) + &waiting_hold(3, OTHER_HEAD),
        THREAD + 1,
    );
    assert_eq!(ctx(dir.path(), second_judge()).release(None, None, None), EXIT_HELD);
    assert!(!patched(dir.path()).contains("verdict=none"));
    assert!(!next_judge_held(dir.path()));
}

/// The first review of a Champion-held PR (`loom:review-requested` beside
/// the hold) is an ordinary pass: recorded without `review=second`, with the
/// thread never asked for.
#[test]
fn a_held_prs_first_review_stays_an_ordinary_record() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    fs::write(
        dir.path().join("pull"),
        format!(
            r#"{{"state":"open","head":"{HEAD}","labels":["loom:blocked","loom:review-requested","loom:reviewing"]}}"#
        ),
    )
    .unwrap();
    fs::write(dir.path().join("checks"), GREEN).unwrap();
    let judge = on("host-a", "run-1");
    fs::write(dir.path().join("rows"), live_row(303, &judge)).unwrap();
    assert_eq!(ctx(dir.path(), judge).release(None, None, None), EXIT_HELD);

    let patch = patched(dir.path());
    assert!(patch.contains(" verdict=none labels=blocked,review-requested -->"), "{patch}");
    assert!(!patch.contains("review=second"), "{patch}");
    // The thread was never read for the proof: no count was asked of the PR.
    assert!(!dir.path().join("pullcomments").exists());
}

/// Repeated misses at one head trip the per-head bound, and the operator's
/// evidence names the stalled lane.
#[test]
fn repeated_second_review_misses_hold_the_pr_for_the_operator() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let now = Utc::now();
    let earlier =
        row_at(
            301,
            now - chrono::Duration::hours(2),
            &first_line_of(&earlier_miss(1, " reaped=timeout")),
        ) + &row_at(302, now - chrono::Duration::hours(1), &first_line_of(&earlier_miss(2, "")));
    let thread = earlier + &owed_thread();
    held_pr(dir.path(), &second_judge(), thread, THREAD + 3);
    assert_eq!(ctx(dir.path(), second_judge()).reap("exited", None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains(&format!(
        "head={HEAD_SHA} verdict=none labels=blocked,pr reaped=exited review=second -->"
    )));

    let holds = super::no_change_hold::hold_comments(dir.path());
    assert_eq!(holds.len(), 1, "{}", patched(dir.path()));
    let hold = &holds[0];
    assert!(
        hold.starts_with("Operator reason: decision — 3 review passes at head `333333333333`"),
        "{hold}"
    );
    assert!(hold.contains(" count=3 role=judge -->"), "{hold}");
    assert!(hold.contains("**Independent second review stalled (#16709).**"), "{hold}");
    assert_eq!(
        hold.matches("no verdict (independent second review)")
            .count(),
        3,
        "{hold}"
    );
    assert!(
        label_writes(dir.path())
            .iter()
            .any(|l| l.contains("labels[]=loom:operator")),
        "{:?}",
        label_writes(dir.path())
    );
    let c = ctx(dir.path(), second_judge());
    assert!(c
        .gh
        .pr_head(77)
        .unwrap()
        .2
        .iter()
        .any(|l| l == "loom:operator"));
    assert!(c.gh.remove_label(77, "loom:operator"));
    assert!(!next_judge_held(dir.path()), "removing the confirmed hold buys another review");
}

/// Keep the fake pull object's count in sync after real claims and pruning.
fn refresh_comment_count(dir: &Path) -> String {
    let rows = fs::read_to_string(dir.join("rows")).unwrap();
    fs::write(dir.join("pullcomments"), rows.lines().count().to_string()).unwrap();
    rows
}

#[test]
fn pruning_keeps_confirmed_misses_past_the_cooldown_window() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let now = Utc::now();
    let judge = second_judge();
    let mut rows = owed_thread();
    for i in 1..=2 {
        rows.push_str(&row_at(
            300 + i,
            now - chrono::Duration::hours(30 - i as i64),
            &first_line_of(&earlier_miss(i, "")).replace("host-z", &judge.host),
        ));
    }
    for i in 1..=4 {
        let probe = on(&judge.host, &format!("step-judge-7-3{i}"));
        rows.push_str(&comment(400 + i, &probe.released_marker_with(" reaped=probefailed")));
    }
    held_state(dir.path(), HEAD, rows.lines().count());
    fs::write(dir.path().join("rows"), rows).unwrap();

    let claimant = ctx(dir.path(), judge);
    assert_eq!(claimant.claim(), EXIT_HELD);
    let rows = refresh_comment_count(dir.path());
    assert_eq!(rows.matches("verdict=none").count(), 2, "{rows}");
    assert_eq!(rows.matches("reaped=probefailed").count(), 3, "{rows}");
    assert_eq!(claimant.reap("exited", None, None), EXIT_HELD);
    assert!(posted(dir.path())
        .iter()
        .any(|body| body.starts_with("Operator reason: decision — 3 review passes")));
    assert!(label_writes(dir.path())
        .iter()
        .any(|l| l.contains("labels[]=loom:operator")));
}

#[test]
fn reacquired_leases_record_one_miss_per_dispatch_on_release_or_reap() {
    for reaped in [false, true] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let judge = second_judge();
        let expired = row_at(
            4,
            Utc::now() - ttl() - chrono::Duration::seconds(1),
            &judge.lease_marker_at(Some(HEAD)),
        );
        held_state(dir.path(), HEAD, THREAD + 1);
        fs::write(dir.path().join("rows"), owed_thread() + &expired).unwrap();
        let claimant = ctx(dir.path(), judge.clone());
        assert_eq!(claimant.claim(), EXIT_HELD);
        refresh_comment_count(dir.path());

        let end = || {
            if reaped {
                claimant.reap("exited", None, None)
            } else {
                claimant.release(None, None, None)
            }
        };
        assert_eq!(end(), EXIT_HELD);
        let rows = refresh_comment_count(dir.path());
        assert_eq!(rows.matches("verdict=none").count(), 1, "{rows}");
        assert!(rows.contains(&judge.released_marker()), "{rows}");
        assert!(!rows.contains(&judge.lease_marker_at(Some(HEAD))), "{rows}");
        // Another row for the same dispatch may become visible after release.
        // Retrying must clean it up without charging the head a second time.
        fs::write(
            dir.path().join("rows"),
            rows + &comment(502, &judge.lease_marker_at(Some(HEAD))),
        )
        .unwrap();
        refresh_comment_count(dir.path());
        assert_eq!(end(), EXIT_HELD);
        let rows = refresh_comment_count(dir.path());
        assert_eq!(rows.matches("verdict=none").count(), 1, "{rows}");
        assert!(!rows.contains(&judge.lease_marker_at(Some(HEAD))), "{rows}");
    }
}

#[test]
fn reacquiring_a_lease_without_runtime_metadata_preserves_accepted_delivery() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let judge = second_judge();
    let expired = row_at(
        4,
        Utc::now() - ttl() - chrono::Duration::seconds(1),
        &judge.lease_marker_at(Some(HEAD)),
    );
    // The first approval is legacy. The reacquiring Judge's approval is
    // accepted through the original dispatch record, while the proof still
    // needs another runtime.
    let rows = approval(2, HEAD, "unknown", "unknown")
        + &waiting_hold(3, HEAD)
        + &expired
        + &approval(5, HEAD, "codex", SECOND);
    held_state(dir.path(), HEAD, rows.lines().count());
    fs::write(dir.path().join("rows"), rows).unwrap();

    let claimant = ctx(dir.path(), on(&judge.host, &judge.sweep));
    assert_eq!(claimant.claim(), EXIT_HELD);
    refresh_comment_count(dir.path());
    assert_eq!(claimant.release(None, None, None), EXIT_HELD);
    assert!(!next_judge_held(dir.path()));
}

#[test]
fn old_duplicate_misses_do_not_extend_the_window_or_trip_the_per_head_limit() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let now = Utc::now();
    let body = first_line_of(&earlier_miss(1, ""));
    let earlier = row_at(301, now - chrono::Duration::hours(2), &body)
        + &row_at(302, now - chrono::Duration::hours(2), &body);
    held_state(dir.path(), HEAD, THREAD + 2);
    fs::write(dir.path().join("rows"), owed_thread() + &earlier).unwrap();
    let claimant = ctx(dir.path(), second_judge());
    assert_eq!(claimant.claim(), EXIT_HELD, "one earlier miss has finished cooling");
    refresh_comment_count(dir.path());
    assert_eq!(claimant.reap("exited", None, None), EXIT_HELD);
    assert!(!label_writes(dir.path())
        .iter()
        .any(|l| l.contains("labels[]=loom:operator")));
}

#[test]
fn a_losing_second_review_claim_reaps_without_spending_an_attempt() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let winner = on("host-a", "step-judge-7-199");
    let judge = second_judge();
    let rows = owed_thread()
        + &comment(4, &winner.lease_marker_at(Some(HEAD)))
        + &comment(5, &judge.lease_marker_at(Some(HEAD)));
    held_state(dir.path(), HEAD, rows.lines().count());
    fs::write(dir.path().join("rows"), rows).unwrap();

    let loser = ctx(dir.path(), judge);
    assert_eq!(loser.claim(), EXIT_PEER);
    assert_eq!(loser.reap(crate::pr_lease_reap::REASON_CLAIMED, None, None), EXIT_HELD);
    let rows = refresh_comment_count(dir.path());
    assert!(rows.contains("reaped=claimed -->"), "{rows}");
    assert!(!rows.contains("verdict=none"), "{rows}");
    assert!(rows.contains(&winner.lease_marker_at(Some(HEAD))), "{rows}");
}

#[test]
fn removing_only_the_operator_label_admits_one_more_second_review() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let now = Utc::now();
    let mut rows = owed_thread();
    for i in 1..=3 {
        rows.push_str(&row_at(
            300 + i,
            now - chrono::Duration::hours(9 - i as i64),
            &first_line_of(&earlier_miss(i, "")),
        ));
    }
    let hold_at = now - chrono::Duration::hours(6);
    let hold = crate::judge_backstop::Hold {
        head: HEAD.into(),
        ci: "-".into(),
        count: 3,
        role: crate::judge_backstop::PassRole::Judge,
        label_applied: true,
        released: None,
    };
    rows.push_str(&row_at(304, hold_at, &crate::judge_backstop::hold_marker(&hold)));
    held_state(dir.path(), HEAD, rows.lines().count());
    fs::write(dir.path().join("rows"), rows).unwrap();

    let claimant = ctx(dir.path(), second_judge());
    assert_eq!(claimant.claim(), EXIT_HELD, "old misses cannot block the one-more-look release");
    refresh_comment_count(dir.path());
    assert_eq!(claimant.reap("exited", None, None), EXIT_HELD);
    assert!(posted(dir.path())
        .iter()
        .any(|body| body.starts_with("Operator reason: decision — 4 review passes")));
    assert!(label_writes(dir.path())
        .iter()
        .any(|l| l.contains("labels[]=loom:operator")));
}

#[test]
fn pruning_preserves_a_dispatch_that_binds_a_standing_approval() {
    use crate::verdict_gate::independent::{prove, Proof};

    let dir = TempDir::new().unwrap();
    let d = dir.path();
    fake_gh(d);
    let mut judge = second_judge();
    judge.host = "host-a".into();
    let mut rows = owed_thread();
    // Four disposable releases and one binding on this host. Pruning should
    // remove the oldest disposable release and leave the proof unchanged.
    for i in 1..=4 {
        let probe = Identity {
            sweep: format!("step-judge-7-3{i}"),
            ..judge.clone()
        };
        rows.push_str(&comment(400 + i, &probe.released_marker_with(" reaped=probefailed")));
    }
    fs::write(d.join("rows"), rows).unwrap();
    fs::write(d.join("count_rows"), "").unwrap();
    held_state(d, HEAD, 7);
    let claimant = ctx(d, judge);
    assert_eq!(claimant.claim(), EXIT_HELD);
    let rows = refresh_comment_count(d);
    assert!(rows.contains(&format!("sweep={FIRST} ")), "{rows}");
    assert_eq!(rows.matches("reaped=probefailed").count(), 3);
    fs::write(d.join("rows"), rows + &approval(501, HEAD, "codex", SECOND)).unwrap();
    assert_eq!(claimant.release(None, None, None), EXIT_HELD);
    let comments = claimant
        .gh
        .complete_proof_comments(77, &claimant.policy)
        .unwrap();
    assert!(matches!(prove(Some(&comments), Some(HEAD), None), Proof::Complete { .. }));
}

#[test]
fn a_stale_pending_approval_cannot_trigger_the_operator_hold() {
    let confirmed = approval(50, HEAD, "codex", SECOND);
    let pending = confirmed.replace("verdict-runtime runtime", "verdict-runtime-pending runtime");
    let outsider = confirmed.replace(
        AUTHOR,
        r#""user":{"login":"outsider","type":"User"},"author_association":"NONE""#,
    );
    // A by-id read can confirm the edit, or leave the outcome unknown.
    // Neither a stale body nor a failed trust/read check is proof of a miss.
    for direct in [Some(&confirmed), Some(&pending), Some(&outsider), None] {
        let dir = TempDir::new().unwrap();
        let d = dir.path();
        fake_gh(d);
        let rows = owed_thread() + &earlier_miss(10, "") + &earlier_miss(11, "") + &pending;
        held_pr(d, &second_judge(), rows, THREAD + 4);
        if let Some(body) = direct {
            fs::write(d.join("comment-50"), body).unwrap();
        }
        let claimant = ctx(d, second_judge());
        let reviewer = Reviewer {
            session: SECOND,
            runtime: Some("codex"),
        };
        let debt = claimant
            .gh
            .second_review_debt(77, &claimant.policy, HEAD, &reviewer);
        if direct == Some(&confirmed) {
            assert_eq!(debt, SecondReviewDebt::Settled);
        } else {
            assert!(matches!(debt, SecondReviewDebt::Unread(_)), "{debt:?}");
        }
        assert_eq!(claimant.release(None, None, None), EXIT_HELD);
        assert!(!patched(d).contains("verdict=none"));
        assert!(label_writes(d).is_empty());
    }
}

#[test]
fn a_rejected_operator_label_does_not_reset_the_cooldown() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    fake_gh(d);
    let rows = owed_thread() + &earlier_miss(10, "") + &earlier_miss(11, "");
    held_pr(d, &second_judge(), rows, THREAD + 3);
    fs::write(d.join("fail_label"), "").unwrap();
    assert_eq!(ctx(d, second_judge()).reap("exited", None, None), EXIT_HELD);
    assert!(label_writes(d)
        .iter()
        .any(|l| l.contains("labels[]=loom:operator")));
    assert!(super::no_change_hold::hold_comments(d).is_empty());
    assert!(next_judge_held(d), "a failed label write is not an operator release");
}

fn first_line_of(row: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(row.trim()).unwrap();
    v["body"]
        .as_str()
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string()
}

fn label_writes(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("labels"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}
