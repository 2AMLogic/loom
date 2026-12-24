//! Tests for PR queue debt per axis: the counting rule, the role runner's
//! queue gate, and the retired `demandWidth` key's warning. Pure over rows
//! and config; none touches the network or a forge.

use super::*;
use crate::role_runner::concurrent_dispatch::queue_listing_has_work;
use crate::role_runner::read_role_runner_config;
use serial_test::serial;

fn row(number: u32, is_pull_request: bool) -> RestIssue {
    RestIssue {
        comments: Some(0),
        number,
        title: None,
        labels: Vec::new(),
        created_at: None,
        updated_at: None,
        closed_at: None,
        state: "open".to_string(),
        body: None,
        author: None,
        author_association: None,
        is_pull_request,
        open_sub_issues: None,
        labels_at: None,
        draft: false,
    }
}

fn workspace(config: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
    std::fs::write(tmp.path().join(".loom").join("config.json"), config).unwrap();
    tmp
}

/// A `label` queue row that also carries each of `extra`.
fn queue_row(number: u32, label: &str, extra: &[&str]) -> RestIssue {
    let mut labels = vec![label.to_string()];
    labels.extend(extra.iter().map(ToString::to_string));
    RestIssue {
        labels,
        ..row(number, true)
    }
}

// -- counting -----------------------------------------------------------------

#[test]
fn only_open_pr_rows_are_counted() {
    let mut closed = row(4, true);
    closed.state = "closed".to_string();
    let rows = vec![row(1, true), row(2, false), row(3, true), closed];
    assert_eq!(count_axis_rows(DebtAxis::Review, &rows), 2);
    assert_eq!(
        count_axis_rows(DebtAxis::Review, rows.iter().filter(|r| r.is_pull_request)),
        2,
        "an iterator of references counts the same"
    );
}

#[test]
fn operator_held_prs_are_not_merge_debt() {
    // #9410: Champion will not merge a `loom:pr` PR that also carries a hold
    // label, so it must not count toward the merge debt the build back-off
    // reads. Review debt is unaffected by the same labels (changes debt has
    // its own, narrower park set — see `parked_prs_are_not_changes_debt`).
    let labelled = |n: u32, label: &str| RestIssue {
        comments: Some(0),
        labels: vec!["loom:pr".to_string(), label.to_string()],
        ..row(n, true)
    };
    let rows = vec![
        row(1, true),
        labelled(2, "loom:operator"),
        labelled(3, "loom:operator-only"),
        labelled(4, "loom:blocked"),
        labelled(5, "loom:auto-merge-ok"),
    ];
    assert_eq!(count_axis_rows(DebtAxis::Merge, &rows), 2, "#1 and #5 only");
    // #11861: review debt skips every park too, loom:operator included.
    assert_eq!(count_axis_rows(DebtAxis::Review, &rows), 2);
    // Every held PR: observed and zero, not unobserved.
    assert_eq!(count_axis_rows(DebtAxis::Merge, &rows[1..4]), 0);
}

#[test]
fn parked_prs_are_not_changes_debt() {
    // #9421: Doctor skips `loom:changes-requested` PRs that carry a park label
    // (`loom:blocked` / `loom:operator`, doctor.md Priority 2), so they must
    // not hold the build back-off engaged. #11861: `loom:operator` is a park
    // on a PR too. `loom:treating` is a live claim: it counts.
    let labelled = |n: u32, label: &str| RestIssue {
        comments: Some(0),
        labels: vec!["loom:changes-requested".to_string(), label.to_string()],
        ..row(n, true)
    };
    let rows = vec![
        labelled(1, "loom:needs-fix"),
        labelled(2, "loom:blocked"), // the Doctor-cycle-cap park
        labelled(3, "loom:operator-only"),
        labelled(4, "loom:operator"),
        labelled(5, "loom:treating"),
    ];
    assert_eq!(count_axis_rows(DebtAxis::Changes, &rows), 2, "#1 and #5");
    assert_eq!(count_axis_rows(DebtAxis::Review, &rows), 2, "review parks the same set");
    assert_eq!(count_axis_rows(DebtAxis::Merge, &rows), 2, "merge set unchanged");
    // Every PR parked: observed and zero, not unobserved.
    assert_eq!(count_axis_rows(DebtAxis::Changes, &rows[1..4]), 0);
}

#[test]
fn review_debt_skips_parked_prs() {
    // #11861: Judge's `pr-queue` drops every parked PR, `loom:operator`
    // included, so none of them is review debt.
    let labelled = |n: u32, label: &str| RestIssue {
        comments: Some(0),
        labels: vec!["loom:review-requested".to_string(), label.to_string()],
        ..row(n, true)
    };
    let rows = vec![
        labelled(1, "loom:blocked"),
        labelled(2, "loom:operator"),
        labelled(3, "loom:operator-only"),
        labelled(4, "loom:treating"),
    ];
    assert_eq!(count_axis_rows(DebtAxis::Review, &rows), 1);
}

#[test]
fn changes_and_review_park_set_is_the_work_finders() {
    // #9421: the changes exclusion reuses the work finder's derived park set
    // rather than a second literal list. #11861: issues and PRs share one park
    // set, so it contains `loom:operator`, and the review axis reads it too.
    for axis in [DebtAxis::Changes, DebtAxis::Review] {
        assert_eq!(axis_park_labels(axis), crate::work_finder::PARK_LABELS.as_slice());
    }
    assert!(axis_park_labels(DebtAxis::Changes).contains(&"loom:operator"));
    assert_eq!(axis_park_labels(DebtAxis::Merge), &MERGE_HOLD_LABELS[..]);
    assert!(MERGE_HOLD_LABELS.contains(&crate::work_finder::FROZEN_LABEL));
    assert!(axis_park_labels(DebtAxis::Changes).contains(&crate::work_finder::FROZEN_LABEL));
}

// -- one all-open listing (#17748) --------------------------------------------

/// The step tick's all-open listing: issues beside PRs, every queue in one
/// set of rows.
fn all_open() -> Vec<RestIssue> {
    let mut closed = queue_row(9, "loom:review-requested", &[]);
    closed.state = "closed".to_string();
    vec![
        queue_row(1, "loom:review-requested", &[]),
        queue_row(2, "loom:review-requested", &["loom:treating"]),
        queue_row(3, "loom:review-requested", &["loom:operator"]),
        queue_row(4, "loom:changes-requested", &[]),
        queue_row(5, "loom:changes-requested", &["loom:blocked"]),
        queue_row(6, "loom:pr", &[]),
        queue_row(7, "loom:pr", &[]),
        queue_row(8, "loom:pr", &["loom:blocked", "loom:operator"]),
        queue_row(10, "loom:issue", &[]),
        RestIssue {
            is_pull_request: false,
            ..queue_row(11, "loom:review-requested", &[])
        },
        closed,
    ]
}

#[test]
fn listing_debt_counts_each_axis_by_its_label_with_the_park_exclusions() {
    let debt = listing_debt(&all_open());
    assert_eq!(
        debt,
        DebtReading {
            review: 2,  // #1 and the live Doctor claim #2
            changes: 1, // #4; the cycle-cap park #5 is no Doctor run's work
            merge: 2,   // #6 and #7; #8 is held for a human
        },
        "issues, closed rows and other queues count on no axis"
    );
    assert_eq!(debt.total(), 5);
    assert_eq!(debt.split(), "review=2 changes=1 merge=2");
    assert_eq!(listing_debt(&[]), DebtReading::default(), "an empty listing is observed zero");
}

#[test]
fn a_champion_hold_out_at_doctor_is_changes_debt() {
    // #11861: the hold sent to Doctor keeps `loom:blocked`, and its body's
    // park record is what tells it from the cycle-cap park.
    let record = crate::park_record::render_park(
        &[],
        Some(crate::champion_hold::HOLD_BY),
        Some("2026-10-14T00:00:00Z"),
        Some(crate::champion_hold::MERGE_RISK_HOLD_REASON),
    );
    let held = RestIssue {
        body: Some(format!("A change.\n\n{record}\n")),
        ..queue_row(1, "loom:changes-requested", &["loom:blocked"])
    };
    assert_eq!(listing_debt(&[held]).changes, 1);
    assert_eq!(
        listing_debt(&[queue_row(2, "loom:changes-requested", &["loom:blocked"])]).changes,
        0
    );
}

/// The champion `loom:pr` gate and the merge debt read the same rows for
/// different things: a held PR wakes the census and is no merge debt, a
/// mergeable one is merge debt and no census. An all-held listing is observed
/// zero merge debt, never unobserved.
#[test]
fn an_all_held_pr_listing_is_zero_merge_debt_and_the_gate_still_opens_the_census() {
    let held = queue_row(1, "loom:pr", &["loom:blocked"]);
    let operator = queue_row(2, "loom:pr", &["loom:operator"]);
    let mergeable = queue_row(3, "loom:pr", &[]);
    let all_held = [held.clone(), operator];
    assert_eq!(listing_debt(&all_held).merge, 0, "observed zero, not unobserved");
    assert!(
        queue_listing_has_work("champion", "loom:pr", &all_held),
        "the census still runs"
    );
    assert_eq!(listing_debt(std::slice::from_ref(&mergeable)).merge, 1);
    assert!(
        !queue_listing_has_work("champion", "loom:pr", std::slice::from_ref(&mergeable)),
        "a mergeable PR is the step tick's item, not the gate's"
    );
    let frozen = queue_row(4, "loom:pr", &["loom:blocked", "loom:frozen"]);
    assert_eq!(listing_debt(std::slice::from_ref(&frozen)).merge, 0);
    assert!(!queue_listing_has_work("champion", "loom:pr", std::slice::from_ref(&frozen)));
}

// -- the role runner's queue gate ---------------------------------------------

/// #11861: a Champion hold sent to Doctor keeps `loom:blocked`, and is still
/// Doctor work: the gate opens on it (its body carries the hold's park record).
/// The Doctor-cycle-cap park, same labels without that record, does not.
#[test]
fn a_champion_hold_out_at_doctor_opens_the_changes_gate() {
    let label = "loom:changes-requested";
    let record = crate::park_record::render_park(
        &[],
        Some(crate::champion_hold::HOLD_BY),
        Some("2026-10-14T00:00:00Z"),
        Some(crate::champion_hold::MERGE_RISK_HOLD_REASON),
    );
    let held = RestIssue {
        body: Some(format!("A change.\n\n{record}\n")),
        ..queue_row(1, label, &["loom:blocked"])
    };
    assert!(listing_has_work(label, std::slice::from_ref(&held)));
    assert_eq!(count_axis_rows(DebtAxis::Changes, std::slice::from_ref(&held)), 1);
    let capped = queue_row(2, label, &["loom:blocked"]);
    assert!(!listing_has_work(label, &[capped]));
    let operator = RestIssue {
        body: held.body.clone(),
        ..queue_row(3, label, &["loom:blocked", "loom:operator"])
    };
    assert!(!listing_has_work(label, &[operator]), "a human hold beside it wins");
    // #17037: a park record newer than the hold (an operator's `by=human`
    // park) supersedes it, and the row is no longer Doctor work; one from
    // before the hold episode is an older leftover.
    let park =
        |at: &str| crate::park_record::render_park(&[], Some("human"), Some(at), Some("wait"));
    let superseded = RestIssue {
        body: Some(format!("A change.\n\n{record}\n\n{}\n", park("2026-12-05T04:27:21Z"))),
        ..queue_row(4, label, &["loom:blocked"])
    };
    assert!(!listing_has_work(label, std::slice::from_ref(&superseded)));
    assert_eq!(count_axis_rows(DebtAxis::Changes, std::slice::from_ref(&superseded)), 0);
    let older = RestIssue {
        body: Some(format!("A change.\n\n{}\n\n{record}\n", park("2026-10-01T00:00:00Z"))),
        ..queue_row(5, label, &["loom:blocked"])
    };
    assert!(listing_has_work(label, std::slice::from_ref(&older)));
}

/// #11861 review: Doctor hands the held PR back to review with `loom:blocked`
/// still on; the review gate opens on it, so Judge's re-approval happens.
#[test]
fn a_champion_hold_handed_back_opens_the_review_gate() {
    let label = "loom:review-requested";
    let record = crate::park_record::render_park(
        &[],
        Some(crate::champion_hold::HOLD_BY),
        Some("2026-10-14T00:00:00Z"),
        Some(crate::champion_hold::CRITICAL_FILE_HOLD_REASON),
    );
    let held = RestIssue {
        body: Some(format!("A change.\n\n{record}\n")),
        ..queue_row(1, label, &["loom:blocked"])
    };
    assert!(listing_has_work(label, std::slice::from_ref(&held)));
    assert_eq!(count_axis_rows(DebtAxis::Review, std::slice::from_ref(&held)), 1);
    assert!(!listing_has_work(label, &[queue_row(2, label, &["loom:blocked"])]));
}

#[test]
fn all_parked_changes_listing_does_not_open_the_gate() {
    // #9435: every open PR is one doctor.md Priority 2 skips, so a Doctor run
    // would find nothing. `loom:blocked` is also the Doctor-cycle-cap park.
    let label = "loom:changes-requested";
    let parked = vec![
        queue_row(1, label, &["loom:blocked"]),
        queue_row(2, label, &["loom:operator-only"]),
        queue_row(3, label, &["loom:blocked", "loom:operator-only"]),
    ];
    assert!(!listing_has_work(label, &parked));
    assert!(!listing_has_work(label, &[]), "an empty listing never opens it");
}

#[test]
fn drainable_changes_pr_opens_the_gate() {
    // One PR Doctor would drain is enough, whatever is parked beside it.
    // `loom:treating` is a live claim, not a park.
    let label = "loom:changes-requested";
    for extra in [&[][..], &["loom:treating"]] {
        let rows = vec![
            queue_row(1, label, &["loom:blocked"]),
            queue_row(2, label, extra),
        ];
        assert!(listing_has_work(label, &rows), "{extra:?}");
    }
    // A drainable label does not rescue a PR that is also parked, and since
    // #11861 `loom:operator` parks a PR on its own.
    let both = [queue_row(1, label, &["loom:treating", "loom:blocked"])];
    assert!(!listing_has_work(label, &both));
    assert!(!listing_has_work(label, &[queue_row(1, label, &["loom:operator"])]));
    // Doctor's queue is open PRs: a closed row or a plain issue is not work.
    let closed = RestIssue {
        state: "closed".to_string(),
        ..queue_row(1, label, &[])
    };
    let issue = RestIssue {
        is_pull_request: false,
        ..queue_row(2, label, &[])
    };
    assert!(!listing_has_work(label, &[closed, issue]));
}

/// #11743: a `loom:frozen` PR is debt on no axis, and an all-frozen queue
/// opens no gate — not even Judge's, whose `pr-queue` drops frozen PRs.
#[test]
fn frozen_prs_are_no_axis_debt_and_open_no_gate() {
    for axis in DebtAxis::ALL {
        let label = axis.label();
        let frozen = queue_row(1, label, &["loom:frozen"]);
        let open = queue_row(2, label, &[]);
        assert_eq!(count_axis_rows(axis, &[frozen.clone(), open.clone()]), 1, "{label}");
        assert!(!listing_has_work(label, std::slice::from_ref(&frozen)), "{label}");
        assert!(listing_has_work(label, &[frozen, open]), "{label}");
    }
}

#[test]
fn review_and_axisless_gates_keep_the_any_row_rule() {
    // #11861: Judge's `pr-queue` drops every parked PR (`loom:operator`
    // included), so an all-parked review queue opens no gate; any other row
    // still does.
    let review = "loom:review-requested";
    let parked = vec![
        queue_row(1, review, &["loom:blocked"]),
        queue_row(2, review, &["loom:operator-only"]),
        queue_row(3, review, &["loom:operator"]),
    ];
    assert!(!listing_has_work(review, &parked));
    assert!(listing_has_work(review, &[queue_row(4, review, &["loom:treating"])]));
    assert!(!listing_has_work(review, &[]));
    // The review gate is not narrowed to open PRs either: any row opens it.
    let issue = RestIssue {
        is_pull_request: false,
        ..queue_row(3, review, &[])
    };
    assert!(listing_has_work(review, &[issue]));

    // A label that feeds no debt axis: any row, parked or not.
    let other = "loom:curated";
    assert_eq!(DebtAxis::for_label(other), None);
    assert!(listing_has_work(other, &[queue_row(1, other, &["loom:blocked"])]));
    assert!(listing_has_work(other, &[row(2, false)]));
    assert!(!listing_has_work(other, &[]));
}

// -- the retired `demandWidth` block ------------------------------------------

#[test]
#[serial] // the warned-keys set and the capturing logger are process-global
fn every_retired_demand_width_key_loads_and_warns_once_per_key() {
    use crate::test_log_capture::capture_logs;
    let set = RETIRED_DEMAND_WIDTH_KEYS
        .iter()
        .map(|k| format!("\"{k}\": 1"))
        .collect::<Vec<_>>()
        .join(",");
    let ws = workspace(&format!(
        r#"{{"autonomous":{{"roleRunner":{{"enabled":true,"demandWidth":{{{set}}}}}}}}}"#
    ));
    let every_key = || {
        RETIRED_DEMAND_WIDTH_KEYS
            .iter()
            .map(|k| format!("demandWidth.{k}"))
            .collect::<BTreeSet<_>>()
    };
    let block = crate::role_runner::concurrent_dispatch::role_runner_block(ws.path());
    assert_eq!(
        retired_demand_width_keys(&block)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        every_key(),
        "every key is named, whatever its value"
    );

    let records = capture_logs(|| {
        let config = read_role_runner_config(ws.path());
        assert_eq!(config.enabled, Some(true), "the config still loads");
    });
    let warned: BTreeSet<String> = records
        .iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .filter_map(|(_, message)| {
            message
                .split_whitespace()
                .find(|word| word.starts_with("autonomous.roleRunner.demandWidth."))
                .map(|word| {
                    word.trim_start_matches("autonomous.roleRunner.")
                        .to_string()
                })
        })
        .collect();
    assert_eq!(warned, every_key(), "one WARN per key, naming it");

    let again = capture_logs(|| {
        let _ = read_role_runner_config(ws.path());
    });
    assert!(
        again.iter().all(
            |(level, message)| !(*level == log::Level::Warn && message.contains("demandWidth"))
        ),
        "warned once per process per key, not per read: {again:?}"
    );
}

#[test]
fn a_retired_block_is_named_alone_when_it_is_no_object_and_never_when_absent() {
    let block = |config: &str| {
        crate::role_runner::concurrent_dispatch::role_runner_block(workspace(config).path())
    };
    assert!(retired_demand_width_keys(&block("{}")).is_empty());
    assert!(
        retired_demand_width_keys(&block(r#"{"autonomous":{"roleRunner":{"demandWidth":null}}}"#))
            .is_empty(),
        "a null block sets nothing"
    );
    assert_eq!(
        retired_demand_width_keys(&block(r#"{"autonomous":{"roleRunner":{"demandWidth":true}}}"#)),
        vec!["demandWidth"],
        "a block that is no object is named once, as itself"
    );
    let config = serde_json::json!({"autonomous": {"roleRunner": {"demandWidth": {
        "laneK": 5, "typo": 1, "skip": null
    }}}});
    assert_eq!(
        retired_demand_width_keys(&config["autonomous"]["roleRunner"]),
        vec!["demandWidth.laneK", "demandWidth.typo"],
        "sorted, and a null key sets nothing"
    );
}
