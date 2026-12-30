//! #18044: where an unmet out-of-band criterion goes, and the worker-pass
//! limit on a returned issue. The criteria are the ones the issue quotes.

use super::*;
use crate::claim_reconciliation::pass_loop::merge_observation::ac_route::{
    route_for_criterion, route_for_report, worker_passes, Route,
};

const BATCH: &str = "Live verification on the batch fleet produces four identifiable results";
const UNCHANGED: &str = "Real runs are unchanged";
const PERSON: &[&str] = &[
    "Live verification on the bench hardware matches the simulation",
    "Manually log in to the dashboard and confirm the live run",
    "Confirm it against production after the deploy",
    "Purchase the evaluation board and do a live run",
    "Observed over several days with no live run failing",
];

/// A closed issue #3 the merge closed, whose classifier reports `criteria`.
fn fixture(criteria: &[&str]) -> (FakeForge, tempfile::TempDir) {
    let (mut f, dir) = close_target_fixture();
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&["loom:building"]));
    let report = criteria
        .iter()
        .map(|c| format!("live verification\t{c}\n"))
        .collect::<String>();
    f.classify.insert("h1".into(), (12, report));
    (f, dir)
}

fn has(f: &FakeForge, label: &str) -> bool {
    f.labels("3").iter().any(|l| l == label)
}

/// A Builder claims the issue at `hour`, and releases it when `released`.
fn pass(f: &FakeForge, hour: u32, released: bool) {
    let event = |kind: &str, minute: u32| {
        serde_json::json!({
            "event": kind,
            "label": {"name": "loom:building"},
            "created_at": format!("2026-11-21T{hour:02}:{minute:02}:00Z"),
        })
    };
    f.push_event("3", event("labeled", 0));
    let mut issues = f.issues.borrow_mut();
    let labels = &mut issues.get_mut("3").unwrap().labels;
    labels.retain(|l| l != "loom:issue" && l != "loom:building");
    if released {
        drop(issues);
        f.push_event("3", event("unlabeled", 30));
        let mut issues = f.issues.borrow_mut();
        issues
            .get_mut("3")
            .unwrap()
            .labels
            .push("loom:issue".into());
    } else {
        labels.push("loom:building".into());
    }
}

/// One tick with a fresh store over `dir`, as after a daemon restart.
fn tick(f: &FakeForge, dir: &tempfile::TempDir) {
    run(f, &RecordStore::for_root(dir.path()), true);
}

#[test]
fn each_quoted_criterion_takes_its_route() {
    assert_eq!(route_for_criterion(BATCH), Route::Queue);
    assert_eq!(route_for_criterion("Monte Carlo passes on a live run"), Route::Queue);
    assert_eq!(route_for_criterion("The testbench simulation is a real run"), Route::Queue);
    for doubtful in [
        UNCHANGED,
        "The output is checked against a real run",
        "Link the tracking issue for the real run",
    ] {
        assert_eq!(route_for_criterion(doubtful), Route::Triage, "{doubtful}");
    }
    for person in PERSON {
        assert_eq!(route_for_criterion(person), Route::Operator, "{person}");
    }
    assert_eq!(route_for_criterion("Confirm on the next real run"), Route::Operator);
    assert_eq!(route_for_criterion("Simulation results over the next week"), Route::Operator);
}

#[test]
fn several_criteria_take_the_most_cautious_route_and_the_unreadable_holds() {
    let line = |c: &str| format!("real run\t{c}\n");
    assert_eq!(route_for_report(&line(BATCH).repeat(2)), Route::Queue);
    assert_eq!(route_for_report(&(line(BATCH) + &line(UNCHANGED))), Route::Triage);
    assert_eq!(
        route_for_report(&(line(BATCH) + &line(UNCHANGED) + &line(PERSON[0]))),
        Route::Operator
    );
    for unreadable in ["", "\n", "no tab in this line", "real run\t "] {
        assert_eq!(route_for_report(unreadable), Route::Operator, "{unreadable:?}");
    }
}

#[test]
fn worker_passes_count_claims_since_the_merge_or_the_last_release() {
    let event = |kind: &str, label: &str, at: &str| serde_json::json!({"event": kind, "label": {"name": label}, "created_at": at});
    let mut rows = vec![
        event("labeled", "loom:building", BEFORE_MERGE),
        event("labeled", "loom:building", AFTER_MERGE),
    ];
    let count = |rows: &[serde_json::Value]| {
        worker_passes(&serde_json::Value::Array(rows.to_vec()).to_string(), MERGED_AT)
    };
    assert_eq!(count(&rows), Some(1));
    rows.push(event("unlabeled", "loom:operator", "2026-11-21T12:00:00Z"));
    assert_eq!(count(&rows), Some(0));
    assert_eq!(worker_passes("", MERGED_AT), None);
    assert_eq!(worker_passes("not json", MERGED_AT), None);
    assert_eq!(worker_passes("[]", "not a time"), None);
}

#[test]
fn a_batch_criterion_returns_the_issue_to_the_queue_for_that_step() {
    let (f, dir) = fixture(&[BATCH]);
    tick(&f, &dir);
    assert_eq!(f.state("3"), "open");
    assert_eq!(f.labels("3"), ["loom:issue"]);
    assert_eq!(f.comment_count("3"), 1);
    let notice = f.issue("3").comments[0].clone();
    assert!(notice.starts_with("<!-- loom:ac-route route=queue pr=9 sha=h1 -->"), "{notice}");
    assert!(notice.contains(&format!("> - [ ] {BATCH}")), "{notice}");
    assert!(notice.contains("for that step only"), "{notice}");
    assert!(notice.contains("<!-- loom:landed-route pr=9 -->"), "{notice}");
    assert!(!notice.contains("loom:ac-verified sha=h1"), "{notice}");
    let head = &f.merged[0].head;
    assert!(
        notice.contains(&format!("`git worktree add --detach .loom/worktrees/ac-step-3 {head}`")),
        "{notice}"
    );
    assert!(
        notice.contains(&format!("where `<head>` is the merged head `{head}`")),
        "{notice}"
    );
    assert!(!notice.contains("origin/<default>"), "{notice}");
    // The step-only procedure travels in the notice, not in the role prompt.
    for step in [
        "git fetch origin refs/pull/9/head",
        "git -C .loom/worktrees/ac-step-3 rev-parse HEAD",
        "`+loom:issue -loom:building`",
        ".no-changes-needed",
    ] {
        assert!(notice.contains(step), "{step}: {notice}");
    }
    assert!(!f.calls().iter().any(|c| c.starts_with("close ")));
}

#[test]
fn an_issue_closed_with_the_queue_label_still_on_is_reopened() {
    let (f, dir) = fixture(&[BATCH]);
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&["loom:issue"]));
    tick(&f, &dir);
    assert_eq!(f.state("3"), "open");
    assert_eq!(f.labels("3"), ["loom:issue"]);
}

#[test]
fn the_return_takes_off_the_gates_own_earlier_operator_hold() {
    let (f, dir) = fixture(&[BATCH]);
    {
        let mut issues = f.issues.borrow_mut();
        let issue = issues.get_mut("3").unwrap();
        issue.labels.push("loom:operator".into());
        issue
            .comments
            .push("<!-- champion:ac-hold pr=8 sha=h0 -->".into());
    }
    tick(&f, &dir);
    assert_eq!(f.labels("3"), ["loom:issue"]);
}

#[test]
fn a_criterion_that_needs_a_person_holds_as_before() {
    for criterion in PERSON {
        let (f, dir) = fixture(&[BATCH, criterion]);
        tick(&f, &dir);
        assert_eq!(f.state("3"), "open", "{criterion}");
        assert!(has(&f, "loom:operator"), "{criterion}");
        assert!(!has(&f, "loom:issue"), "{criterion}");
        assert_eq!(f.hold_notices("3", "pr=9 sha=h1"), 1, "{criterion}");
    }
}

#[test]
fn a_doubtful_match_goes_to_triage_once() {
    let (f, dir) = fixture(&[UNCHANGED]);
    tick(&f, &dir);
    assert_eq!(f.state("3"), "open");
    assert_eq!(f.labels("3"), ["loom:triage"]);
    assert!(f.issue("3").comments[0].starts_with("<!-- loom:ac-route route=triage "));
    // The Curator keeps the issue; observing the merge again changes nothing.
    f.issues.borrow_mut().get_mut("3").unwrap().labels = vec!["loom:curated".into()];
    RecordStore::for_root(dir.path()).remove(9).unwrap();
    tick(&f, &dir);
    assert_eq!(f.labels("3"), ["loom:curated"]);
    assert_eq!(f.comment_count("3"), 1);
}

#[test]
fn a_return_that_cannot_be_justified_is_the_operator_hold() {
    type Spoil = fn(&mut FakeForge);
    let cases: [(&str, Spoil); 5] = [
        ("untrusted author", |f| f.untrusted_author = true),
        ("frozen", |f| {
            f.issues
                .borrow_mut()
                .get_mut("3")
                .unwrap()
                .labels
                .push("loom:frozen".into());
        }),
        ("someone else's hold", |f| {
            f.issues
                .borrow_mut()
                .get_mut("3")
                .unwrap()
                .labels
                .push("loom:operator".into());
        }),
        ("unreadable timeline", |f| f.timeline.borrow_mut().clear()),
        ("unattributable notice", |f| {
            f.outsider_comments
                .push("<!-- loom:ac-route route=queue pr=9 sha=h1 -->".into());
        }),
    ];
    for (name, spoil) in cases {
        let (mut f, dir) = fixture(&[BATCH]);
        spoil(&mut f);
        tick(&f, &dir);
        assert!(has(&f, "loom:operator"), "{name}");
        assert!(!has(&f, "loom:issue"), "{name}");
        assert_eq!(f.hold_notices("3", "pr=9 sha=h1"), 1, "{name}");
    }
}

#[test]
fn a_label_write_that_fails_is_retried_from_the_notice() {
    let (mut f, dir) = fixture(&[BATCH]);
    f.fail_helpers.push("forge_gh_remove_label_rl_safe");
    tick(&f, &dir);
    assert!(!has(&f, "loom:issue"));
    assert!(!RecordStore::for_root(dir.path())
        .load(9)
        .unwrap()
        .complete());
    f.fail_helpers.clear();
    tick(&f, &dir);
    assert_eq!(f.labels("3"), ["loom:issue"]);
    assert_eq!(f.comment_count("3"), 1);
}

#[test]
fn two_passes_without_evidence_hold_the_issue() {
    let (f, dir) = fixture(&[BATCH]);
    tick(&f, &dir);
    pass(&f, 12, true);
    // Re-processing the merge record, twice, does not count as a pass.
    for _ in 0..2 {
        RecordStore::for_root(dir.path()).remove(9).unwrap();
        tick(&f, &dir);
    }
    assert_eq!(f.labels("3"), ["loom:issue"]);
    pass(&f, 13, true);
    tick(&f, &dir);
    assert_eq!(f.state("3"), "open");
    assert_eq!(f.labels("3"), ["loom:operator"]);
    assert_eq!(f.hold_notices("3", "pr=9 sha=h1"), 1);
    assert!(f.issue("3").comments[1].contains("2 worker passes"));
    // A replay on a host with no record keeps the hold.
    RecordStore::for_root(dir.path()).remove(9).unwrap();
    tick(&f, &dir);
    assert_eq!(f.labels("3"), ["loom:operator"]);
}

#[test]
fn a_third_claim_does_not_outrun_the_limit() {
    let (f, dir) = fixture(&[BATCH]);
    tick(&f, &dir);
    pass(&f, 12, true);
    pass(&f, 13, false);
    tick(&f, &dir);
    // Only one pass has finished while the second is running.
    assert!(!has(&f, "loom:operator"));
    pass(&f, 14, false);
    tick(&f, &dir);
    assert!(has(&f, "loom:operator"));
}

#[test]
fn a_released_hold_restarts_the_count() {
    let (f, dir) = fixture(&[BATCH]);
    tick(&f, &dir);
    pass(&f, 12, true);
    pass(&f, 13, true);
    tick(&f, &dir);
    f.issues.borrow_mut().get_mut("3").unwrap().labels = vec!["loom:issue".into()];
    f.push_event(
        "3",
        serde_json::json!({
            "event": "unlabeled",
            "label": {"name": "loom:operator"},
            "created_at": "2026-11-21T13:45:00Z",
        }),
    );
    pass(&f, 14, true);
    tick(&f, &dir);
    assert_eq!(f.labels("3"), ["loom:issue"]);
}

#[test]
fn a_later_merge_that_adds_no_evidence_counts_the_passes_already_made() {
    let (mut f, dir) = fixture(&[BATCH]);
    tick(&f, &dir);
    pass(&f, 12, true);
    pass(&f, 13, false);
    f.merged.push(MergedPull {
        number: 10,
        head: "h2".into(),
        merged_at: "2026-11-21T13:30:00Z".into(),
        body: "Closes #3\n".into(),
        ..merged_row()
    });
    let verdict = f.classify["h1"].clone();
    f.classify.insert("h2".into(), verdict);
    tick(&f, &dir);
    assert!(has(&f, "loom:operator"));
    assert!(!has(&f, "loom:issue"));
}

#[test]
fn a_finished_or_attested_step_is_no_longer_watched() {
    for closed in [true, false] {
        let (mut f, dir) = fixture(&[BATCH]);
        tick(&f, &dir);
        pass(&f, 12, true);
        pass(&f, 13, true);
        if closed {
            f.issues.borrow_mut().get_mut("3").unwrap().state = "closed".into();
        } else {
            f.classify.insert("h1".into(), (11, String::new()));
        }
        tick(&f, &dir);
        assert!(!has(&f, "loom:operator"), "closed={closed}");
        assert!(RecordStore::for_root(dir.path()).steps().is_empty(), "closed={closed}");
    }
}

#[test]
fn with_the_gate_off_nothing_is_held_for_passes() {
    let (f, dir) = fixture(&[BATCH]);
    tick(&f, &dir);
    pass(&f, 12, true);
    pass(&f, 13, true);
    run(&f, &RecordStore::for_root(dir.path()), false);
    assert_eq!(f.labels("3"), ["loom:issue"]);
}

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn install_classifier(root: &Path) {
    let scripts = root.join(".loom/scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/scripts/classify-ac-verification.sh"),
        scripts.join("classify-ac-verification.sh"),
    )
    .unwrap();
}

#[test]
fn a_notice_alone_never_verifies_the_criterion_it_quotes() {
    let dir = tempfile::tempdir().unwrap();
    install_classifier(dir.path());
    let forge = GhForge::new(Path::new("gh"), dir.path());
    let classify = |criterion: &str, evidence: &str| {
        let body = format!("## Acceptance criteria\n\n- [ ] {criterion}\n");
        forge.classify_ac(&body, evidence, HEAD).unwrap().0
    };
    let marker = format!("<!-- loom:ac-verified sha={HEAD} -->");
    for base in [BATCH, UNCHANGED, PERSON[0]] {
        for criterion in [base.to_string(), format!("{base}, ending with `{marker}`")] {
            let (mut f, dir) = fixture(&[&criterion]);
            f.merged[0].head = HEAD.into();
            let verdict = f.classify["h1"].clone();
            f.classify.insert(HEAD.into(), verdict);
            tick(&f, &dir);
            let notice = f.issue("3").comments[0].clone();
            assert_eq!(classify(&criterion, &notice), 12, "{notice}");
        }
    }
    // The same quotation unescaped would have counted.
    let criterion = format!("{BATCH}, ending with `{marker}`");
    assert_eq!(classify(&criterion, &criterion), 11);
}

/// A merge replay over a trusted notice as it was posted before markers in
/// quoted criteria were escaped.
fn stored_notice_fixture(marker_prefix: &str) -> (FakeForge, tempfile::TempDir) {
    let (mut f, dir) = close_target_fixture();
    install_classifier(dir.path());
    f.classifier_root = Some(dir.path().to_owned());
    f.merged[0].head = HEAD.into();
    let criterion = format!("{BATCH}, ending with `<!-- loom:ac-verified sha={HEAD} -->`");
    let notice = format!("<!-- {marker_prefix} pr=9 sha={HEAD} -->\n> - [ ] {criterion}");
    let mut issue = FakeIssue::closed(&["loom:building"]);
    issue.body = format!("## Acceptance criteria\n\n- [ ] {criterion}");
    issue.comments.push(notice);
    f.issues.borrow_mut().insert("3".into(), issue);
    (f, dir)
}

#[test]
fn a_stored_notice_keeps_its_route_without_satisfying_the_close_check() {
    for (prefix, label) in [
        ("loom:ac-route route=queue", "loom:issue"),
        ("loom:ac-route route=triage", "loom:triage"),
        ("champion:ac-hold", "loom:operator"),
    ] {
        let (f, dir) = stored_notice_fixture(prefix);
        tick(&f, &dir);
        assert_eq!(f.state("3"), "open", "{prefix}");
        assert!(has(&f, label), "{prefix}");
        assert_eq!(f.comment_count("3"), 1, "{prefix}");
    }
}

#[test]
fn only_a_separate_observation_clears_the_watch_after_two_worker_passes() {
    for attested in [false, true] {
        let (f, dir) = stored_notice_fixture("loom:ac-route route=queue");
        tick(&f, &dir);
        pass(&f, 12, true);
        pass(&f, 13, true);
        if attested {
            f.issues
                .borrow_mut()
                .entry("9".into())
                .or_default()
                .comments
                .push(format!(
                    "Ran the job and observed four results.\n<!-- loom:ac-verified sha={HEAD} -->"
                ));
        }
        tick(&f, &dir);
        assert_eq!(has(&f, "loom:operator"), !attested);
        assert_eq!(RecordStore::for_root(dir.path()).step("3").is_some(), !attested);
    }
}

/// A notice posted before an upgrade is never rewritten, and still says to run
/// at the branch tip. The role text its reader follows has to override that.
#[test]
fn the_builder_contracts_override_a_queued_notice_that_names_a_branch_tip() {
    let minimal = include_str!("../../../../defaults/roles/minimal/builder.md");
    let full = include_str!("../../../../defaults/.claude/commands/loom/builder-pr-checks.md");
    for text in [
        "Even if it says `origin/<default>`",
        "run its criteria only at its `sha=`",
        "git fetch origin refs/pull/<pr>/head",
        "post no `loom:ac-verified` marker; leave it open",
    ] {
        assert!(minimal.contains(text), "{text}");
    }
    assert!(full.contains("These steps replace any checkout the\nnotice itself gives"));
}
