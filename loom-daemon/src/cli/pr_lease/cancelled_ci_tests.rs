//! #17037: a Judge's `ci-pending` release on a head that only unreplaced
//! completed cancellations hold spends the head's one rerun — the record
//! first, then the rerun — and the next pass on the same evidence parks the
//! PR. A queued or running replacement keeps the pending-CI handback.

use super::*;
use crate::judge_backstop as rules;

const DESIGN: &str = "design netlist checks";
const OTHER: &str = "4444444444444444444444444444444444444444";

/// One check run of workflow run `run` (`status`, `conclusion`), named after
/// the job that hit its time limit on gf180-antifuse#744.
fn run(status: &str, conclusion: Option<&str>, run: u64) -> String {
    let conclusion = conclusion.map_or("null".to_string(), |c| format!("\"{c}\""));
    format!(
        r#"{{"name":"{DESIGN}","status":"{status}","conclusion":{conclusion},"details_url":"https://github.com/acme/widgets/actions/runs/{run}/job/1"}}"#
    )
}

fn checks(rows: &[String]) -> String {
    format!(r#"{{"total_count":{},"check_runs":[{}]}}"#, rows.len(), rows.join(","))
}

/// The fake forge with a PR at `HEAD` whose check runs are `rows`.
fn pr_with(dir: &Path, rows: &[String]) {
    fake_gh(dir);
    waiting_pr(dir);
    fs::write(dir.join("checks"), checks(rows)).unwrap();
    fs::write(dir.join("status"), r#"{"state":"pending","statuses":[],"total_count":0}"#).unwrap();
    fs::write(dir.join("pullbody"), "A change.\n").unwrap();
}

fn cancelled() -> String {
    run("completed", Some("cancelled"), 744)
}

/// One Judge pass on `host`: claim, then release with `ci-pending`.
fn pass(dir: &Path, host: &str) {
    assert_eq!(ctx(dir, on(host, "run-1")).claim(), EXIT_HELD);
    assert_eq!(
        ctx(dir, on(host, "run-1")).release(Some(rules::SKIP_CI_PENDING), None, None),
        EXIT_HELD
    );
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_default()
}

/// gf180-antifuse#744: the first pass spends the head's one rerun and posts
/// its record; the pass that finds the record and the same cancellation, with
/// nothing queued or running, parks the PR and asks for no second rerun.
#[test]
fn a_cancelled_check_gets_one_rerun_per_head_and_then_a_park() {
    let dir = TempDir::new().unwrap();
    pr_with(dir.path(), &[cancelled()]);
    pass(dir.path(), "host-a");
    let reruns = read(dir.path(), "reruns");
    assert_eq!(
        reruns.trim(),
        "api -X POST --include repos/acme/widgets/actions/runs/744/rerun-failed-jobs"
    );
    let bodies = read(dir.path(), "bodies");
    assert!(
        bodies.contains(&format!(
            "<!-- loom:judge-ci-rerun sha={HEAD} runs=744 -->\n**Judge: CI re-run requested"
        )),
        "{bodies}"
    );
    // The rerun was accepted: the PR stays in review, unparked.
    assert!(!dir.path().join("labels").exists(), "no label written");
    assert!(!dir.path().join("pr_bodies").exists(), "no park record");

    // The same evidence on the next pass: parked, and no second rerun.
    pass(dir.path(), "host-b");
    assert_eq!(read(dir.path(), "reruns"), reruns, "one rerun per head");
    assert!(read(dir.path(), "labels").contains("labels[]=loom:blocked"));
    let parked = read(dir.path(), "pr_bodies");
    assert!(
        parked.contains("<!-- loom:park Blocked by: (unstated) by=judge at=")
            && parked.contains(&format!(
                "reason=\"CI check {DESIGN} cancelled at head {}; the one rerun allowed for this \
                 head did not replace it\"",
                &HEAD[..12]
            )),
        "{parked}"
    );
    assert!(parked.starts_with("A change.\n\n<!-- loom:park "), "{parked}");
    assert!(
        read(dir.path(), "bodies").contains(&format!(
            "<!-- loom:judge-ci-park sha={HEAD} -->\n**Judge parked this PR (#17037).**"
        )),
        "one note names the park"
    );
}

/// The allowance is per PR **head**: a push gives the new head its own.
#[test]
fn a_new_head_has_its_own_rerun() {
    let dir = TempDir::new().unwrap();
    pr_with(dir.path(), &[cancelled()]);
    pass(dir.path(), "host-a");
    let pull = format!(
        r#"{{"state":"open","head":"{OTHER}","labels":["loom:review-requested","loom:reviewing"]}}"#
    );
    fs::write(dir.path().join("pull"), pull).unwrap();
    fs::write(dir.path().join("checks"), checks(&[run("completed", Some("cancelled"), 750)]))
        .unwrap();
    pass(dir.path(), "host-b");
    assert_eq!(read(dir.path(), "reruns").lines().count(), 2, "{}", read(dir.path(), "reruns"));
    assert!(!dir.path().join("labels").exists(), "the new head is not parked");
}

/// Genuinely queued or running checks — a replacement for the cancellation
/// included — are the pending-CI handback: nothing is spent and nothing is
/// parked. A `timed_out` check is the red path, and a cancellation a passing
/// sibling replaced holds nothing.
#[test]
fn a_running_replacement_keeps_the_pending_handback() {
    for rows in [
        vec![cancelled(), run("in_progress", None, 745)],
        vec![cancelled(), run("queued", None, 745)],
        vec![run("completed", Some("timed_out"), 745)],
        vec![cancelled(), run("completed", Some("success"), 745)],
    ] {
        let dir = TempDir::new().unwrap();
        pr_with(dir.path(), &rows);
        pass(dir.path(), "host-a");
        nothing_spent(dir.path(), &format!("{rows:?}"));
    }
}

/// A rerun GitHub refused spends the allowance all the same: with nothing
/// queued or running, the PR is parked at once rather than handed back.
#[test]
fn a_refused_rerun_parks_at_once() {
    let dir = TempDir::new().unwrap();
    pr_with(dir.path(), &[cancelled()]);
    fs::write(
        dir.path().join("fail_rerun"),
        "gh: Resource not accessible by integration (HTTP 403)\n",
    )
    .unwrap();
    pass(dir.path(), "host-a");
    assert!(read(dir.path(), "reruns").contains("/actions/runs/744/rerun-failed-jobs"));
    assert!(
        read(dir.path(), "bodies").contains("<!-- loom:judge-ci-rerun sha="),
        "record first"
    );
    assert!(read(dir.path(), "labels").contains("labels[]=loom:blocked"));
    assert!(read(dir.path(), "pr_bodies").contains("the rerun GitHub was asked for was refused"));
}

/// A cancellation no workflow run can be asked to re-run (a third-party check
/// with no Actions URL) buys nothing: the PR is parked at once, with no rerun
/// requested and no record posted.
#[test]
fn an_unaddressable_cancellation_parks_at_once() {
    let dir = TempDir::new().unwrap();
    let bare = r#"{"name":"coveralls","status":"completed","conclusion":"cancelled"}"#;
    pr_with(dir.path(), &[bare.to_string()]);
    pass(dir.path(), "host-a");
    assert!(!dir.path().join("reruns").exists());
    assert!(!read(dir.path(), "bodies").contains("loom:judge-ci-rerun"));
    assert!(read(dir.path(), "labels").contains("labels[]=loom:blocked"));
    assert!(read(dir.path(), "pr_bodies").contains("no workflow run behind it could be re-run"));
}

/// Nothing was spent: no rerun, no label, no park record — and no note of
/// this policy among the comments (a claim posts its own lease).
fn nothing_spent(dir: &Path, why: &str) {
    for spent in ["reruns", "labels", "pr_bodies"] {
        assert!(!dir.join(spent).exists(), "{why}: {spent} was written");
    }
    let bodies = read(dir, "bodies");
    assert!(!bodies.contains("loom:judge-ci-"), "{why}: a note was posted: {bodies}");
}

/// Only a Judge's own `ci-pending` handback spends anything: another skip
/// reason, a reap, or a Doctor's release leaves the head alone.
#[test]
fn only_a_judge_pending_ci_release_spends_the_rerun() {
    // No skip reason (an older prompt).
    let dir = TempDir::new().unwrap();
    pr_with(dir.path(), &[cancelled()]);
    assert_eq!(ctx(dir.path(), on("host-a", "run-1")).claim(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), on("host-a", "run-1")).release(None, None, None), EXIT_HELD);
    nothing_spent(dir.path(), "no skip reason");

    // A reap: the daemon's, not a pass's own handback.
    let dir = TempDir::new().unwrap();
    pr_with(dir.path(), &[cancelled()]);
    assert_eq!(ctx(dir.path(), on("host-a", "run-1")).claim(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), on("host-a", "run-1")).reap("timeout", None, None), EXIT_HELD);
    nothing_spent(dir.path(), "a reap");

    // A Doctor's release.
    let dir = TempDir::new().unwrap();
    pr_with(dir.path(), &[cancelled()]);
    let doctor = Identity {
        role: Role::Doctor,
        host: "host-a".into(),
        sweep: "run-1".into(),
        step: None,
        runtime: None,
    };
    assert_eq!(ctx(dir.path(), doctor.clone()).claim(), EXIT_HELD);
    assert_eq!(
        ctx(dir.path(), doctor).release(Some(rules::SKIP_CI_PENDING), None, None),
        EXIT_HELD
    );
    nothing_spent(dir.path(), "a Doctor");
}
