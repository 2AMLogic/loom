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

/// A held approval at `HEAD`, claimed by the second-runtime Judge `who`, with
/// `rows` beside its live lease and the PR reporting `comments` comments.
fn held_pr(dir: &Path, who: &Identity, rows: String, comments: usize) {
    fs::write(
        dir.join("pull"),
        format!(
            r#"{{"state":"open","head":"{HEAD}","labels":["loom:blocked","loom:pr","loom:reviewing"]}}"#
        ),
    )
    .unwrap();
    fs::write(dir.join("pullcomments"), comments.to_string()).unwrap();
    fs::write(dir.join("checks"), GREEN).unwrap();
    let own = serde_json::json!({
        "id": 4,
        "updated_at": stamp(Utc::now()),
        "body": format!(
            "<!-- loom:pr-lease role=judge host={} sweep={} step=judge runtime=codex -->\nPR #77's lease.",
            who.host, who.sweep
        ),
    })
    .to_string();
    let own = format!("{},{AUTHOR}}}\n", own.trim_end_matches('}'));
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
    ctx(dir, on("host-c", "run-3")).claim() == backstop::EXIT_BACKSTOP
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
    assert_eq!(ctx(dir.path(), second_judge()).reap("exited"), EXIT_HELD);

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

/// The reproduced stall (#17488): the session's eligibility probe failed
/// before the claim — an older `loom-daemon` in its container — so the step
/// exited 0 with `failed` / `probe_failed` and the daemon reaped its lease.
/// The reap says so on the PR and counts nothing: no hold is armed.
#[test]
fn a_second_review_the_session_never_reached_leaves_its_reason_and_no_hold() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    held_pr(dir.path(), &second_judge(), owed_thread(), THREAD + 1);
    assert_eq!(
        ctx(dir.path(), second_judge()).reap(crate::pr_lease_reap::REASON_PROBE_FAILED),
        EXIT_HELD
    );

    let patch = patched(dir.path());
    assert!(
        patch.contains(&format!("sweep={SECOND} step=judge runtime=codex reaped=probefailed -->")),
        "{patch}"
    );
    assert!(!patch.contains("verdict=none"), "{patch}");
    assert!(!next_judge_held(dir.path()), "a pass that never ran arms nothing");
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
    assert_eq!(ctx(dir.path(), second_judge()).reap("exited"), EXIT_HELD);
    assert!(patched(dir.path()).contains(&format!(
        "head={HEAD_SHA} verdict=none labels=blocked,pr reaped=exited review=second -->"
    )));

    let holds: Vec<String> = fs::read_to_string(dir.path().join("bodies"))
        .unwrap_or_default()
        .split("\n--\n")
        .filter(|b| b.starts_with("Operator reason:"))
        .map(str::to_string)
        .collect();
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
