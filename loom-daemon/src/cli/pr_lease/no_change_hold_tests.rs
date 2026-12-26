//! #15967: the per-head bound. A release or a reap that makes a PR's
//! no-change review passes at one head reach the limit holds the PR for the
//! operator: one comment with the evidence, `loom:operator`, and a
//! `hold.transition` add in the pick journal. The count spans both roles and
//! ignores the label digest, so a review/Doctor cycle that flips the verdict
//! label between passes is bounded; the windowed hold never saw it.

use super::*;

const OTHER: &str = "2222222222222222222222222222222222222222";

const GREEN: &str = r#"{"total_count":1,"check_runs":[{"name":"lint","status":"completed","conclusion":"success","completed_at":"2026-11-29T10:00:00Z"}]}"#;

/// The PR read: open at `head` with `labels`.
fn pr_at(dir: &Path, head: &str, labels: &[&str]) {
    let labels = labels
        .iter()
        .map(|l| format!("\"{l}\""))
        .collect::<Vec<_>>()
        .join(",");
    fs::write(
        dir.join("pull"),
        format!(r#"{{"state":"open","head":"{head}","labels":[{labels}]}}"#),
    )
    .unwrap();
}

fn doctor_on(host: &str, sweep: &str) -> Identity {
    Identity {
        role: Role::Doctor,
        host: host.into(),
        sweep: sweep.into(),
        step: None,
        runtime: None,
    }
}

/// A Doctor's live lease row, which recorded `head` at its claim.
fn doctor_lease(id: u64, holder: &Identity, head: Option<&str>) -> String {
    let at = stamp(Utc::now());
    format!(
        r#"{{"id":{id},"updated_at":"{at}","body":"{}",{AUTHOR}}}"#,
        holder.lease_marker_at(head)
    ) + "\n"
}

/// A trusted no-change record row of either role.
fn record_row(id: u64, at: DateTime<Utc>, role: &str, digest: &str, extra: &str) -> String {
    row_at(
        id,
        at,
        &format!(
            "<!-- loom:pr-lease-released role={role} host=old sweep=prior head={HEAD} \
             verdict=none labels={digest}{extra} -->"
        ),
    )
}

/// The full bodies the fake `gh` was asked to POST.
fn bodies(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("bodies"))
        .unwrap_or_default()
        .split("\n--\n")
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .collect()
}

fn label_writes(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("labels"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

pub(super) fn hold_comments(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("rows"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter_map(|row| {
            let body = row["body"].as_str()?;
            crate::judge_backstop::parse_hold(body).map(|_| body.to_string())
        })
        .collect()
}

/// Two earlier passes at the head at different digests — the label flipped
/// between them — one Judge and one Doctor: the cycle the windowed hold never
/// saw. The third pass is the one under test.
fn two_earlier_passes() -> String {
    let now = Utc::now();
    record_row(301, now - chrono::Duration::minutes(40), "judge", "review-requested", "")
        + &record_row(302, now - chrono::Duration::minutes(20), "doctor", "changes-requested", "")
}

#[test]
fn the_third_no_change_pass_at_a_head_holds_the_pr_for_the_operator() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing"]);
    fs::write(dir.path().join("checks"), GREEN).unwrap();
    let judge = on("host-a", "run-3");
    fs::write(dir.path().join("rows"), two_earlier_passes() + &live_row(303, &judge)).unwrap();
    assert_eq!(ctx(dir.path(), judge.clone()).release(None, None, None), EXIT_HELD);

    // This pass's record landed, and with it the head has three.
    let patch = patched(dir.path());
    assert!(
        patch.contains(&format!(" head={HEAD} verdict=none labels=review-requested")),
        "{patch}"
    );
    // One comment: the operator's reason, the hold record, the evidence.
    let holds = hold_comments(dir.path());
    assert_eq!(holds.len(), 1, "{}", label_writes(dir.path()).join("\n"));
    let hold = &holds[0];
    assert!(
        hold.starts_with("Operator reason: decision — 3 review passes at head `333333333333`"),
        "{hold}"
    );
    let lines: Vec<&str> = hold.lines().collect();
    assert!(
        lines[2].starts_with(&format!("<!-- loom:no-change-hold head={HEAD} ci=p0:")),
        "the record is the third line: {}",
        lines[2]
    );
    assert!(lines[2].ends_with(" count=3 role=judge -->"), "{}", lines[2]);
    assert!(hold.contains("| 1 | judge | no verdict | "), "{hold}");
    assert!(hold.contains("| 2 | doctor | no change | "), "{hold}");
    assert!(hold.contains("| 3 | judge | no verdict | "), "{hold}");
    assert!(hold.contains("CI concluded at this head; nothing failing"), "{hold}");
    assert!(hold.contains("1. **Fix the cause, then remove `loom:operator`.**"), "{hold}");
    assert!(hold.contains("hyperparameters.rework.noChangePassesPerHead"), "{hold}");
    // The label: the hold itself.
    assert_eq!(
        label_writes(dir.path()),
        vec![
            "api -X POST repos/acme/widgets/issues/77/labels -f labels[]=loom:operator --silent"
                .to_string()
        ]
    );
}

#[test]
fn below_the_limit_nothing_is_held() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing"]);
    fs::write(dir.path().join("checks"), GREEN).unwrap();
    let judge = on("host-a", "run-2");
    fs::write(
        dir.path().join("rows"),
        record_row(
            301,
            Utc::now() - chrono::Duration::minutes(40),
            "judge",
            "review-requested",
            "",
        ) + &live_row(302, &judge),
    )
    .unwrap();
    assert_eq!(ctx(dir.path(), judge).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains("verdict=none"), "the record is still written");
    assert!(hold_comments(dir.path()).is_empty());
    assert!(label_writes(dir.path()).is_empty());
}

/// A gate-refused pass writes a record that cools the PR briefly but is not
/// a no-change pass: it neither counts nor trips.
#[test]
fn a_gate_refused_pass_never_trips_the_hold() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing"]);
    let judge = on("host-a", "run-3");
    fs::write(dir.path().join("rows"), two_earlier_passes() + &live_row(303, &judge)).unwrap();
    assert_eq!(
        ctx(dir.path(), judge).release(Some("gate-refused:stale-read"), None, None),
        EXIT_HELD
    );
    assert!(patched(dir.path()).contains("refused=stale-read"));
    assert!(hold_comments(dir.path()).is_empty());
    assert!(label_writes(dir.path()).is_empty());
}

/// A Doctor's pass is a no-change pass when the PR is at the head its lease
/// found (the lease's own `head=`, so a push does not count) and was not
/// parked; a hand-back to review at the same head changed nothing either.
#[test]
fn a_doctor_pass_without_a_push_is_recorded_and_a_push_is_not() {
    let waiting = ["loom:changes-requested", "loom:treating"];
    for (claimed, head, labels, recorded) in [
        (Some(HEAD), HEAD, waiting.as_slice(), true),
        (Some(HEAD), OTHER, waiting.as_slice(), false),
        (Some(HEAD), HEAD, &["loom:review-requested"][..], true),
        (Some(HEAD), HEAD, &["loom:changes-requested", "loom:blocked"][..], false),
        (None, HEAD, waiting.as_slice(), false),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        pr_at(dir.path(), head, labels);
        let doctor = doctor_on("host-a", "sweep-d");
        fs::write(dir.path().join("rows"), doctor_lease(400, &doctor, claimed)).unwrap();
        assert_eq!(ctx(dir.path(), doctor.clone()).release(None, None, None), EXIT_HELD);
        let patch = patched(dir.path());
        let marker = format!(
            "<!-- loom:pr-lease-released role=doctor host=host-a sweep=sweep-d head={head} \
             verdict=none labels={}",
            crate::judge_backstop::label_digest(labels)
        );
        assert_eq!(
            patch.contains(&marker),
            recorded,
            "claimed={claimed:?} head={head} labels={labels:?}: {patch}"
        );
    }
}

#[test]
fn a_reaped_doctor_pass_counts_but_a_runtime_fault_does_not() {
    for (reason, recorded) in [("timeout", true), ("exited", true), ("seat_busy", false)] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        pr_at(dir.path(), HEAD, &["loom:changes-requested", "loom:treating"]);
        let doctor = doctor_on("host-a", "sweep-d");
        fs::write(dir.path().join("rows"), doctor_lease(400, &doctor, Some(HEAD))).unwrap();
        assert_eq!(ctx(dir.path(), doctor).reap(reason, None, None), EXIT_HELD);
        let patch = patched(dir.path());
        assert_eq!(
            patch.contains(&format!(
                "role=doctor host=host-a sweep=sweep-d head={HEAD} verdict=none \
                 labels=changes-requested reaped={reason} -->"
            )),
            recorded,
            "{reason}: {patch}"
        );
    }
}

/// The trip never adds a second hold: a PR already carrying `loom:operator`
/// (a human's) is left as it is, record and all.
#[test]
fn the_trip_leaves_a_human_hold_alone() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing", "loom:operator"]);
    let judge = on("host-a", "run-3");
    fs::write(dir.path().join("rows"), two_earlier_passes() + &live_row(303, &judge)).unwrap();
    assert_eq!(ctx(dir.path(), judge).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains("verdict=none"));
    assert!(hold_comments(dir.path()).is_empty());
    assert!(label_writes(dir.path()).is_empty());
}

/// The "already held" guard reads the hold set, not the one active name: a PR
/// parked under a retired operator name (unmigrated, #11795) or frozen
/// mid-flight (#11743) gets no evidence comment and no `loom:operator` on top
/// of the hold it already carries. Before, the guard compared against the bare
/// literal, so those PRs were held twice over.
#[test]
fn the_trip_leaves_a_pr_under_a_retired_hold_name_or_frozen_alone() {
    for held in [
        "loom:operator-only",
        "loom:operator-decision",
        "loom:operator-mechanical",
        "loom:operator-blocked",
        "loom:frozen",
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing", held]);
        let judge = on("host-a", "run-3");
        fs::write(dir.path().join("rows"), two_earlier_passes() + &live_row(303, &judge)).unwrap();
        let code = ctx(dir.path(), judge).release(None, None, None);
        assert_eq!(code, EXIT_HELD, "{held}");
        assert!(
            patched(dir.path()).contains("verdict=none"),
            "{held}: this pass's record still lands"
        );
        assert!(
            hold_comments(dir.path()).is_empty(),
            "{held}: {}",
            bodies(dir.path()).join("\n--\n")
        );
        assert!(label_writes(dir.path()).is_empty(), "{held}");
    }
}

/// `Gh::remove_label` reads a 404 as "already off" — the end state the caller
/// wanted — and any other failure as `false`. The name is percent-encoded in
/// the path: a bare `DELETE …/labels` would strip every label.
#[test]
fn a_label_already_gone_reads_as_removed() {
    let delete = "api -X DELETE repos/acme/widgets/issues/77/labels/loom%3Aoperator --silent";

    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let c = ctx(dir.path(), on("host-a", "run-2"));
    assert!(c.gh.remove_label(77, "loom:operator"), "a 2xx is off");
    assert_eq!(label_writes(dir.path()), vec![delete.to_string()]);

    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let c = ctx(dir.path(), on("host-a", "run-2"));
    fs::write(dir.path().join("fail_label_404"), "").unwrap();
    assert!(c.gh.remove_label(77, "loom:operator"), "a 404 is already off");
    assert_eq!(label_writes(dir.path()), vec![delete.to_string()]);

    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let c = ctx(dir.path(), on("host-a", "run-2"));
    fs::write(dir.path().join("fail_label"), "").unwrap();
    assert!(!c.gh.remove_label(77, "loom:operator"), "a 403 is a failure, not off");
}

/// A record the release did not manage to write trips nothing.
#[test]
fn a_release_whose_record_write_fails_trips_nothing() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing"]);
    let judge = on("host-a", "run-3");
    fs::write(dir.path().join("fail_patch"), "").unwrap();
    fs::write(dir.path().join("rows"), two_earlier_passes() + &live_row(303, &judge)).unwrap();
    assert_eq!(ctx(dir.path(), judge).release(None, None, None), EXIT_HELD);
    assert!(hold_comments(dir.path()).is_empty());
    assert!(label_writes(dir.path()).is_empty());
}

/// Doctor and Judge claims record the head they found on their leases, so
/// the release can tell whether the PR moved.
#[test]
fn a_pr_claim_records_its_head_and_the_lease_head_parses_back() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:changes-requested"]);
    let doctor = doctor_on("host-a", "sweep-d");
    assert_eq!(ctx(dir.path(), doctor.clone()).claim(), EXIT_HELD);
    assert_eq!(posted(dir.path()), vec![doctor.lease_marker_at(Some(HEAD))]);
    assert_eq!(lease_head(&doctor.lease_marker_at(Some(HEAD))).as_deref(), Some(HEAD));
    assert_eq!(
        lease_head(&doctor.lease_marker_at(Some(&HEAD.to_ascii_uppercase()))).as_deref(),
        Some(HEAD),
        "the head is lower-cased like a record's"
    );
    assert_eq!(lease_head(&doctor.lease_marker()), None, "an older marker");
    assert_eq!(lease_head(&on("host-a", "s").lease_marker()), None);
    assert_eq!(lease_head(&doctor.lease_marker_at(Some("not-a-sha"))), None);
    assert_eq!(lease_head(&format!("prose\n{}", doctor.lease_marker_at(Some(HEAD)))), None);
    // `parse_record` never reads the token: identity is role, host, sweep.
    assert_eq!(parse_record(&doctor.lease_marker_at(Some(HEAD))), Some(Record::Lease(doctor)));
    // The Judge's backstop check already reads the head; the lease uses
    // the same snapshot without a second PR read.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested"]);
    let judge = on("host-a", "sweep-j");
    assert_eq!(ctx(dir.path(), judge.clone()).claim(), EXIT_HELD);
    assert_eq!(posted(dir.path()), vec![judge.lease_marker_at(Some(HEAD))]);
    assert_eq!(
        fs::read_to_string(dir.path().join("pulled"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // A late first review cannot charge a pass to a different known head.
    pr_at(dir.path(), OTHER, &["loom:review-requested"]);
    assert_eq!(ctx(dir.path(), judge).reap("timeout", None, None), EXIT_HELD);
    assert!(!patched(dir.path()).contains("verdict=none"));
}

/// `backstop-clear` is also the operator's release of the hold: the records
/// rewrite, the daemon's standing hold is marked released and the label
/// comes off — while someone else's hold stays.
#[test]
fn backstop_clear_lifts_the_daemons_hold_with_the_records() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:operator"]);
    let now = Utc::now();
    let hold = crate::judge_backstop::Hold {
        head: HEAD.into(),
        ci: "p1:abc".into(),
        count: 3,
        role: crate::judge_backstop::PassRole::Judge,
        label_applied: true,
        released: None,
    };
    let mut rows = String::new();
    for (id, min) in [(301, 40), (302, 200), (303, 700)] {
        rows.push_str(&record_row(
            id,
            now - chrono::Duration::minutes(min),
            "judge",
            "review-requested",
            "",
        ));
    }
    rows.push_str(&serde_json::json!({
        "id": 304,
        "updated_at": stamp(now),
        "body": format!("Operator reason: decision — …\n{}\nprose", crate::judge_backstop::hold_marker(&hold)),
        "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
        "author_association": "NONE",
    })
    .to_string());
    rows.push('\n');
    fs::write(dir.path().join("rows"), rows).unwrap();
    let c = ctx(dir.path(), on("host-b", "run-2"));
    assert_eq!(
        backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::Pr(77), c.ttl),
        EXIT_HELD
    );
    let patch = patched(dir.path());
    assert!(patch.contains("comments/304"), "the hold record is rewritten: {patch}");
    assert!(patch.contains("released=backstop-clear"), "{patch}");
    assert_eq!(
        label_writes(dir.path()),
        vec![
            "api -X DELETE repos/acme/widgets/issues/77/labels/loom%3Aoperator --silent"
                .to_string()
        ]
    );
    assert!(posted(dir.path()).is_empty(), "no new comment");

    // Someone else's `loom:operator` (no hold record): the records clear,
    // the label stays.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:operator"]);
    let mut rows = String::new();
    for (id, min) in [(301, 40), (302, 200), (303, 700)] {
        rows.push_str(&record_row(
            id,
            now - chrono::Duration::minutes(min),
            "judge",
            "review-requested",
            "",
        ));
    }
    fs::write(dir.path().join("rows"), rows).unwrap();
    let c = ctx(dir.path(), on("host-b", "run-2"));
    assert_eq!(
        backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::Pr(77), c.ttl),
        EXIT_HELD
    );
    assert!(patched(dir.path()).contains("verdict=cleared"));
    assert!(label_writes(dir.path()).is_empty(), "not the daemon's hold");
}

#[test]
fn targeted_clear_releases_an_aged_hold_and_reports_a_failed_removal() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    fake_gh(d);
    pr_at(d, HEAD, &["loom:pr", "loom:blocked", "loom:operator"]);
    let old = Utc::now() - chrono::Duration::hours(26);
    let mut rows = String::new();
    for id in 1..=3 {
        rows.push_str(&record_row(id, old, "judge", "blocked,pr", " review=second"));
    }
    // A legacy standing hold is also explicitly releasable.
    rows.push_str(&row_at(
        4,
        old,
        &format!("<!-- loom:no-change-hold head={HEAD} ci=- count=3 role=judge -->"),
    ));
    fs::write(d.join("rows"), &rows).unwrap();
    let c = ctx(d, on("host-b", "clear"));
    let clear =
        || backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::Pr(77), c.ttl);
    fs::write(d.join("fail_label"), "").unwrap();
    assert_eq!(clear(), backstop::EXIT_CLEAR_FAILED);
    assert!(patched(d).is_empty());
    fs::remove_file(d.join("fail_label")).unwrap();
    assert_eq!(clear(), EXIT_HELD);
    assert!(patched(d).contains("released=backstop-clear"));
    assert!(!patched(d).contains("verdict=cleared"), "aged records stay intact");
    assert_eq!(
        label_writes(d)
            .iter()
            .filter(|l| l.contains("DELETE") && l.contains("/labels/loom%3Aoperator"))
            .count(),
        2
    );
    assert_eq!(clear(), EXIT_HELD);
    assert_eq!(label_writes(d).len(), 2, "retry leaves the released hold alone");
}

/// The limit is the `rework.noChangePassesPerHead` hyperparameter: a lower
/// value trips earlier.
#[test]
fn the_limit_comes_from_the_hyperparameter_block() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::create_dir_all(dir.path().join(".loom")).unwrap();
    fs::write(
        dir.path().join(".loom/config.json"),
        r#"{"hyperparameters": {"rework": {"noChangePassesPerHead": 2}}}"#,
    )
    .unwrap();
    pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing"]);
    let judge = on("host-a", "run-2");
    fs::write(
        dir.path().join("rows"),
        record_row(
            301,
            Utc::now() - chrono::Duration::minutes(40),
            "judge",
            "review-requested",
            "",
        ) + &live_row(302, &judge),
    )
    .unwrap();
    assert_eq!(ctx(dir.path(), judge).release(None, None, None), EXIT_HELD);
    let holds = hold_comments(dir.path());
    assert_eq!(holds.len(), 1, "two passes reach a limit of two");
    assert!(holds[0].contains("count=2 role=judge"), "{}", holds[0]);
    assert!(holds[0].contains("(default 3; currently 2)"), "{}", holds[0]);
}

/// The trip journals one `hold.transition` add for the daemon to emit: reason
/// `no-change-hold`, the role and the count, and `confirmed` only when the
/// label write held.
#[test]
fn the_trip_journals_one_hold_transition_with_the_role_and_the_count() {
    use crate::observability::pick_journal::set_test_journal;

    for fail_label in [false, true] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        pr_at(dir.path(), HEAD, &["loom:review-requested", "loom:reviewing"]);
        if fail_label {
            fs::write(dir.path().join("fail_label"), "").unwrap();
        }
        let judge = on("host-a", "run-3");
        fs::write(
            dir.path().join("rows"),
            record_row(
                301,
                Utc::now() - chrono::Duration::minutes(40),
                "judge",
                "review-requested",
                "",
            ) + &record_row(
                302,
                Utc::now() - chrono::Duration::minutes(20),
                "doctor",
                "changes-requested",
                "",
            ) + &live_row(303, &judge),
        )
        .unwrap();
        let journal = dir.path().join("journal.jsonl");
        set_test_journal(Some(journal.clone()));
        let code = ctx(dir.path(), judge).release(None, None, None);
        set_test_journal(None);
        assert_eq!(code, EXIT_HELD, "the trip never changes the exit code");
        assert_eq!(hold_comments(dir.path()).len(), usize::from(!fail_label));
        assert_eq!(posted(dir.path()).len(), 1, "both attempts explain the trip");
        let entries: Vec<serde_json::Value> = fs::read_to_string(&journal)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let holds: Vec<&serde_json::Value> = entries
            .iter()
            .filter(|e| e.get("kind").and_then(serde_json::Value::as_str) == Some("hold"))
            .collect();
        assert_eq!(holds.len(), 1, "{entries:?}");
        let hold = holds[0];
        assert_eq!(hold["transition"], "add");
        assert_eq!(hold["reason_code"], "no-change-hold");
        assert_eq!(hold["trigger"], "lease_pr_release");
        assert_eq!(hold["role"], "judge");
        assert_eq!(hold["count"], 3);
        assert_eq!(hold["number"], 77);
        assert_eq!(hold["confirmed"], !fail_label);
    }
}
