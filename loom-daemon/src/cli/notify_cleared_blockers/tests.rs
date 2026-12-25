//! Unit tests for the pure pieces of `notify-cleared-blockers` (#9102).
//!
//! The `gh`-calling paths are exercised by the stubbed-`gh` shell suite,
//! `defaults/scripts/tests/test-merge-pr-notify-cleared-blockers.sh` — the
//! same split `cli/stale_blocked.rs` uses. The population filter itself
//! (`cited_among`) is tested in `stale_blocked/tests.rs`, and the cited-only
//! gathering's forge-call counts in `stale_blocked/notify_tests.rs`.

use super::*;
use crate::dep_recheck::extract;
use crate::stale_blocked::cited_among;
use crate::stale_blocked::notify::has_marker;

fn input_with_comment(body: &str) -> extract::Input {
    extract::Input {
        body: String::new(),
        comments: vec![extract::Comment {
            author: extract::Author::default(),
            body: body.to_string(),
            ..extract::Comment::default()
        }],
        ..extract::Input::default()
    }
}

#[test]
fn marker_is_stable_and_number_specific() {
    assert_eq!(marker_for(180), "<!-- loom:blocker-cleared:#180 -->");
    assert_ne!(marker_for(180), marker_for(18));
}

#[test]
fn has_marker_finds_a_prior_notification_for_that_number_only() {
    let i = input_with_comment(&comment_body(Artifact::Issue, &[180], &[], None));
    assert!(has_marker(&i, 180));
    assert!(!has_marker(&i, 18), "#18's marker must not match inside #180's");
    assert!(!has_marker(&i, 181));
}

#[test]
fn comment_body_names_every_cited_number_and_carries_each_marker() {
    let reasons = vec!["prose reference #180 is CLOSED".to_string()];
    let b = comment_body(Artifact::Issue, &[180, 200], &reasons, None);
    assert!(b.contains("#180, #200 just closed"));
    assert!(b.contains("this issue's `loom:blocked`"));
    assert!(b.contains("- prose reference #180 is CLOSED"));
    assert!(b.contains(&marker_for(180)));
    assert!(b.contains(&marker_for(200)));
}

#[test]
fn comment_body_names_a_pr_as_a_pr() {
    assert!(comment_body(Artifact::Pr, &[7], &[], None).contains("this PR's"));
}

#[test]
fn the_posted_comment_never_cites_its_own_closed_number_as_a_blocker() {
    // Even if the bot login differs from DEFAULT_BOT_LOGIN (so the extractor
    // counts this comment), the notification must not read as a fresh
    // `Blocked by #N` citation that re-triggers itself.
    let i = input_with_comment(&comment_body(
        Artifact::Issue,
        &[180],
        &["x".to_string()],
        Some(&edit(&["loom:blocked"])),
    ));
    assert!(cited_among(Artifact::Issue, &i, &[180]).is_empty());
}

#[test]
fn parse_close_targets_reads_every_closing_reference() {
    let out = br#"{"closingIssuesReferences":[{"number":200},{"number":201}]}"#;
    assert_eq!(parse_close_targets(out), Ok(vec![200, 201]));
}

#[test]
fn parse_close_targets_treats_no_references_as_empty_not_an_error() {
    assert_eq!(parse_close_targets(br#"{"closingIssuesReferences":[]}"#), Ok(vec![]));
    assert_eq!(parse_close_targets(b"{}"), Ok(vec![]));
}

#[test]
fn parse_close_targets_reports_unreadable_output_as_an_error() {
    assert!(parse_close_targets(b"not json").is_err());
}

/// #10515: the per-merge path must stay on the batched REST + ETag gatherer.
/// A per-artifact `gh issue view` here is a GraphQL read per open
/// `loom:blocked` artifact per merge — the regression this pins.
#[test]
fn notify_never_reads_the_forge_per_artifact() {
    let src = include_str!("../notify_cleared_blockers.rs");
    for banned in [
        "dep_recheck::forge",
        "gh_query",
        "\"issue\", \"view\"",
        "stale_blocked::gather",
        "list_blocked",
    ] {
        assert!(!src.contains(banned), "notify_cleared_blockers.rs must not use `{banned}`");
    }
}

/// #9274: an Unticked citer is notified, and the reason names the unticked box.
#[test]
fn unticked_reason_names_the_ref_and_the_unticked_box() {
    let r = unticked_reason(&["#200".to_string()], 0);
    assert!(r.contains("#200"), "{r}");
    assert!(r.contains("checklist box is still unticked"), "{r}");
    assert!(!r.contains("no readable ref"), "{r}");
    let r = unticked_reason(&[], 2);
    assert!(r.contains("2 unchecked line(s) with no readable ref"), "{r}");
}

fn labels(ls: &[&str]) -> Vec<String> {
    ls.iter().map(|l| (*l).to_string()).collect()
}

fn park(by: &str, blocker: i64) -> String {
    format!("body\n<!-- loom:park Blocked by: #{blocker} by={by} -->\n")
}

/// The unpark edit an issue carrying `ls` gets, on no split tracker.
fn edit(ls: &[&str]) -> UnparkEdit {
    UnparkEdit::new(&labels(ls), false)
}

fn ev(states: &[(i64, &str)]) -> Evidence {
    Evidence {
        prose: states
            .iter()
            .map(|(number, state)| crate::dep_recheck::premise::Ref {
                number: *number,
                state: (*state).to_string(),
            })
            .collect(),
        ..Evidence::default()
    }
}

/// #13331: the observed case. One Curator-authored blocker, merged.
#[test]
fn unpark_single_merged_curator_blocker() {
    let l = labels(&["loom:blocked"]);
    assert!(unpark_eligible(Artifact::Issue, &l, &park("curator", 7), &ev(&[(7, "MERGED")])));
    assert!(unpark_eligible(Artifact::Issue, &l, &park("curator", 7), &ev(&[(7, "CLOSED")])));
}

#[test]
fn no_unpark_while_any_blocker_is_still_open() {
    let l = labels(&["loom:blocked"]);
    let body = format!("{}{}", park("curator", 7), park("curator", 8));
    assert!(!unpark_eligible(Artifact::Issue, &l, &body, &ev(&[(7, "MERGED"), (8, "OPEN")])));
    // A PR closed unmerged is abandoned work, not a cleared blocker.
    assert!(!unpark_eligible(
        Artifact::Issue,
        &l,
        &park("curator", 7),
        &ev(&[(7, "CLOSED_UNMERGED")])
    ));
}

#[test]
fn no_unpark_for_a_park_not_authored_by_the_curator() {
    let l = labels(&["loom:blocked"]);
    for by in ["human", "doctor", "builder"] {
        assert!(
            !unpark_eligible(Artifact::Issue, &l, &park(by, 7), &ev(&[(7, "MERGED")])),
            "{by}"
        );
    }
    let mixed = format!("{}{}", park("curator", 7), park("human", 8));
    assert!(!unpark_eligible(
        Artifact::Issue,
        &l,
        &mixed,
        &ev(&[(7, "MERGED"), (8, "MERGED")])
    ));
    // Reason-only record: no named blocker.
    let reason = "<!-- loom:park Blocked by: (unstated) by=curator reason=\"wait\" -->";
    assert!(!unpark_eligible(Artifact::Issue, &l, reason, &ev(&[(7, "MERGED")])));
}

#[test]
fn no_unpark_under_a_hold_label_or_for_a_pr_or_with_an_unticked_dependency() {
    let body = park("curator", 7);
    let merged = ev(&[(7, "MERGED")]);
    for hold in ["loom:operator", "loom:frozen", "external"] {
        let l = labels(&["loom:blocked", hold]);
        assert!(!unpark_eligible(Artifact::Issue, &l, &body, &merged), "{hold}");
    }
    assert!(!unpark_eligible(Artifact::Issue, &labels(&["loom:curated"]), &body, &merged));
    assert!(!unpark_eligible(Artifact::Pr, &labels(&["loom:blocked"]), &body, &merged));
    let mut unticked = merged.clone();
    unticked.unparsed_unchecked = 1;
    assert!(!unpark_eligible(Artifact::Issue, &labels(&["loom:blocked"]), &body, &unticked));
}

/// #17441: the stage labels take no part in eligibility. A pre-curation park
/// is admitted exactly as a curated one, and its labels choose the
/// destination: `loom:triage` wins, beside `loom:curated` or not.
#[test]
fn a_preliminary_triage_park_is_eligible_and_routed_to_curator() {
    let body = park("curator", 7);
    let merged = ev(&[(7, "MERGED")]);
    for ls in [
        vec!["loom:blocked", "loom:triage"],
        vec!["loom:blocked", "loom:triage", "loom:curated"],
    ] {
        let l = labels(&ls);
        assert!(unpark_eligible(Artifact::Issue, &l, &body, &merged), "{ls:?}");
        assert_eq!(UnparkEdit::new(&l, false).destination, Destination::Triage, "{ls:?}");
    }
    for ls in [vec!["loom:blocked"], vec!["loom:blocked", "loom:curated"]] {
        assert_eq!(
            UnparkEdit::new(&labels(&ls), false).destination,
            Destination::Curated,
            "{ls:?}"
        );
    }
}

/// #17441: a successful unpark leaves exactly one of the two stage labels. An
/// issue that still carries `loom:triage` returns to Curator — no
/// `loom:curated` is added, and one beside `loom:triage` is removed — while a
/// park without `loom:triage` keeps the #13331 restoration. The argv and the
/// journal are read off the same edit, so each states the actual mutations.
#[test]
fn an_unpark_leaves_exactly_one_stage_label() {
    let only = ["issue", "edit", "12", "--remove-label", "loom:blocked"];
    for (input, want, argv, journal) in [
        // A pre-curation park: the iapyx#34 shape.
        (
            vec!["loom:blocked", "loom:triage", "loom:important"],
            vec!["loom:triage", "loom:important"],
            only.to_vec(),
            "+ -loom:blocked",
        ),
        // Both stage labels on input: loom:triage stays, alone.
        (
            vec!["loom:curated", "loom:blocked", "loom:triage"],
            vec!["loom:triage"],
            only.to_vec(),
            "+ -loom:blocked,loom:curated",
        ),
        // A curated park that lost its label: restored.
        (
            vec!["loom:blocked"],
            vec!["loom:curated"],
            only.to_vec(),
            "+loom:curated -loom:blocked",
        ),
        // A curated park that kept it: nothing is asked of loom:curated.
        (
            vec!["loom:blocked", "loom:curated"],
            vec!["loom:curated"],
            only.to_vec(),
            "+ -loom:blocked",
        ),
    ] {
        let e = UnparkEdit::new(&labels(&input), false);
        let mut result: Vec<&str> = input
            .iter()
            .copied()
            .filter(|l| !e.removed().contains(l))
            .collect();
        result.extend(e.added());
        assert_eq!(result, want, "resulting labels of {input:?}");
        assert_eq!(e.release_args("12"), argv, "release argv for {input:?}");
        assert_eq!(
            format!("+{} -{}", e.added().join(","), e.removed().join(",")),
            journal,
            "journal of {input:?}"
        );
        assert_ne!(result.contains(&"loom:triage"), result.contains(&"loom:curated"));
    }
}

/// #17441: on the triage destination the notice says the issue returned to
/// Curator and claims no curation — no `loom:curated` restoration, no points
/// label or curation marker — while promotion stays undecided.
#[test]
fn a_parked_triage_issue_is_announced_as_returned_to_curator() {
    for ls in [
        vec!["loom:blocked", "loom:triage"],
        vec!["loom:blocked", "loom:triage", "loom:curated"],
    ] {
        let body = comment_body(Artifact::Issue, &[7], &[], Some(&edit(&ls)));
        assert!(body.contains("**Unparked**"), "{ls:?}: {body}");
        assert!(body.contains("has returned to Curator"), "{ls:?}: {body}");
        assert!(!body.contains("restored"), "{ls:?}: {body}");
        assert!(!body.contains("loom:points"), "{ls:?}: {body}");
        assert!(
            body.contains("Promotion to `loom:issue` is unchanged: Champion or a human decides."),
            "{ls:?}: {body}"
        );
        assert!(body.contains(&marker_for(7)), "idempotency marker must survive");
    }
    // Only an edit that removes loom:curated says so.
    let one =
        comment_body(Artifact::Issue, &[7], &[], Some(&edit(&["loom:blocked", "loom:triage"])));
    assert!(one.contains("`loom:blocked` was removed. "), "{one}");
    assert!(!one.contains("were removed"), "{one}");
    let both = comment_body(
        Artifact::Issue,
        &[7],
        &[],
        Some(&edit(&["loom:blocked", "loom:triage", "loom:curated"])),
    );
    assert!(both.contains("`loom:blocked` and `loom:curated` were removed. "), "{both}");
}

#[test]
fn comment_states_the_unpark_transition_only_when_it_happened() {
    let yes = comment_body(Artifact::Issue, &[7], &[], Some(&edit(&["loom:blocked"])));
    assert!(yes.contains("**Unparked**") && yes.contains("`loom:curated`"), "{yes}");
    assert!(!yes.contains("Re-check whether"), "{yes}");
    let no = comment_body(Artifact::Issue, &[7], &[], None);
    assert!(!no.contains("Unparked") && no.contains("Re-check whether"), "{no}");
    assert!(yes.contains(&marker_for(7)), "idempotency marker must survive");
}

/// #17222: an unpark of a finished split tracker also drops the `loom:issue`
/// it carries — the children carry the code, so it must not stay dispatchable
/// — and the comment states it. Every other unpark is the #13331 edit,
/// unchanged.
#[test]
fn a_finished_split_tracker_is_unparked_without_the_queue_label() {
    assert_eq!(
        UnparkEdit::new(&labels(&["loom:issue", "loom:blocked"]), true).release_args("12"),
        vec![
            "issue",
            "edit",
            "12",
            "--remove-label",
            "loom:blocked",
            "--remove-label",
            "loom:issue",
        ]
    );
    assert_eq!(
        edit(&["loom:blocked"]).release_args("12"),
        vec!["issue", "edit", "12", "--remove-label", "loom:blocked"]
    );

    let split = comment_body_for(
        Artifact::Issue,
        &[7],
        &[],
        Some(&edit(&["loom:blocked"])),
        false,
        Split::AllClosed(&[8, 9]),
    );
    assert!(split.contains("**Unparked**") && split.contains("`loom:curated`"), "{split}");
    assert!(split.contains("split tracker whose children are all closed (#8 #9)"), "{split}");
    assert!(split.contains("`loom:issue` was removed"), "{split}");
    assert!(!split.contains("Promotion to `loom:issue` is unchanged"), "{split}");

    let plain = comment_body_for(
        Artifact::Issue,
        &[7],
        &[],
        Some(&edit(&["loom:blocked"])),
        false,
        Split::Untouched,
    );
    assert!(plain.contains("Promotion to `loom:issue` is unchanged"), "{plain}");
    assert!(!plain.contains("split tracker"), "{plain}");
}

/// #17729: a release that dropped `loom:issue` and then found a child no
/// longer closed says that, with the same reasons and markers as the notice it
/// replaces, and never calls the tracker finished.
#[test]
fn a_reopened_split_child_is_announced_without_the_all_closed_claim() {
    let reasons = vec!["prose reference #7 is CLOSED".to_string()];
    let reopened = comment_body_for(
        Artifact::Issue,
        &[7, 200],
        &reasons,
        Some(&edit(&["loom:blocked", "loom:triage"])),
        true,
        Split::Reopened,
    );
    assert!(reopened.contains("**Unparked**"), "{reopened}");
    assert!(reopened.contains("#7, #200 closed"), "{reopened}");
    assert!(reopened.contains("- prose reference #7 is CLOSED"), "{reopened}");
    assert!(reopened.contains("has returned to Curator"), "{reopened}");
    assert!(
        reopened.contains("`loom:issue` was removed with the hold and has been put back (#17222)"),
        "{reopened}"
    );
    assert!(!reopened.contains("children are all closed"), "{reopened}");
    assert!(!reopened.contains("Promotion to `loom:issue` is unchanged"), "{reopened}");
    assert!(reopened.contains(&marker_for(7)) && reopened.contains(&marker_for(200)));
}

/// #17728: only a later stage label retires a pending notice. A mismatch
/// that shows no forward progress keeps it: no stage label, an unfinished
/// curation pass, or a hold on the expected stage. On the curated
/// destination a promotion is the confirmed stage, delivered as usual.
#[test]
fn a_pending_notice_is_superseded_only_by_a_later_stage() {
    let triage = edit(&["loom:blocked", "loom:triage"]);
    for (ls, later) in [
        (vec!["loom:curated"], Some("loom:curated")),
        (vec!["loom:curated", "loom:issue"], Some("loom:curated")),
        (vec!["points:2", "loom:issue"], Some("loom:issue")),
        (vec!["loom:curated", "loom:operator"], Some("loom:curated")),
        (vec![], None),
        (vec!["loom:triage"], None),
        (vec!["loom:curated", "loom:triage"], None),
        (vec!["loom:triage", "loom:operator"], None),
    ] {
        assert_eq!(triage.superseded_by(&labels(&ls)), later, "{ls:?}");
    }
    let curated = edit(&["loom:blocked", "loom:curated"]);
    for ls in [
        vec!["loom:issue"],
        vec!["loom:triage"],
        vec![],
        vec!["loom:frozen"],
    ] {
        assert_eq!(curated.superseded_by(&labels(&ls)), None, "{ls:?}");
    }
    // A finished split tracker's release took its queue label off, so the
    // label coming back is a later stage; on the triage destination the
    // issue is still waiting for Curator.
    let split = UnparkEdit::new(&labels(&["loom:blocked", "loom:issue"]), true);
    assert_eq!(
        split.superseded_by(&labels(&["loom:curated", "loom:issue"])),
        Some("loom:issue")
    );
    assert_eq!(split.superseded_by(&labels(&["loom:curated"])), None);
    let split_in_triage =
        UnparkEdit::new(&labels(&["loom:blocked", "loom:triage", "loom:issue"]), true);
    assert_eq!(split_in_triage.superseded_by(&labels(&["loom:triage", "loom:issue"])), None);
    assert_eq!(split_in_triage.superseded_by(&labels(&["loom:issue"])), Some("loom:issue"));
}

/// #17222: the split state is read only where there is a queue label to drop,
/// and only for an issue whose repository resolved. The unreadable case, an
/// error here since #17729, runs through the stubbed-`gh` suite.
#[test]
fn the_split_state_is_read_only_for_a_queued_issue_in_a_resolved_repository() {
    let root = Path::new("/nonexistent");
    let parked = labels(&["loom:blocked", "loom:curated"]);
    assert!(
        finished_split_children(root, Some("o/r"), 12, &parked)
            .unwrap()
            .is_empty(),
        "no queue label: no read"
    );
    let queued = labels(&["loom:blocked", "loom:issue"]);
    assert!(
        finished_split_children(root, None, 12, &queued)
            .unwrap()
            .is_empty(),
        "no resolved repository: no read"
    );
}

#[test]
fn resweep_cited_is_local_sorted_and_deduplicated() {
    use crate::dep_recheck::{named::Dep, premise::Ref};
    let ev = Evidence {
        prose: vec![
            Ref {
                number: 9,
                state: "CLOSED".into(),
            },
            Ref {
                number: 3,
                state: "CLOSED".into(),
            },
        ],
        named: vec![
            Dep {
                number: 3,
                repo: None,
                ..Default::default()
            },
            Dep {
                number: 77,
                repo: Some("o/r".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert_eq!(resweep_cited(&ev), vec![3, 9]);
}

#[test]
fn resweep_conflicts_with_closed_and_pr_and_replaces_them() {
    use clap::Parser;
    #[derive(Parser)]
    struct W {
        #[command(flatten)]
        a: NotifyClearedBlockersArgs,
    }
    assert!(W::try_parse_from(["x", "--resweep"]).is_ok());
    assert!(W::try_parse_from(["x", "--resweep", "--closed", "5"]).is_err());
    assert!(W::try_parse_from(["x", "--resweep", "--pr", "5"]).is_err());
    assert!(W::try_parse_from(["x"]).is_err());
    assert!(W::try_parse_from(["x", "--closed", "5"]).is_ok());
}

#[test]
fn resweep_comments_only_where_the_unpark_happened() {
    assert!(resweep_skips_comment(true, false, false), "failed unpark: no comment");
    assert!(!resweep_skips_comment(true, false, true));
    assert!(!resweep_skips_comment(true, true, true), "dry run");
    assert!(!resweep_skips_comment(false, false, false), "close-triggered mode unchanged");
}

#[test]
fn resweep_comment_does_not_say_just_closed() {
    let b = comment_body_for(
        Artifact::Issue,
        &[7],
        &[],
        Some(&edit(&["loom:blocked"])),
        true,
        Split::Untouched,
    );
    assert!(b.contains("#7 closed,") && !b.contains("just closed"));
}

#[test]
fn unrepresentable_dependent_number_cannot_write() {
    assert!(!post_comment(Artifact::Pr, -1, "body", "acme/repo", Path::new(".")));
    assert!(!write(
        i64::MAX,
        "acme/repo",
        Path::new("."),
        "notify.unpark",
        &edit(&["loom:blocked"]).release_args(&i64::MAX.to_string()),
    ));
}

/// #14465: a fleet resweep may only hand the broker numbers the evidence
/// shows resolved (the broker re-verifies closure server-side).
#[test]
fn resolved_cited_keeps_resolved_local_numbers_only() {
    let mut evidence = ev(&[(10, "MERGED"), (11, "OPEN")]);
    evidence.named = vec![
        crate::dep_recheck::named::Dep {
            number: 12,
            repo: None,
            checked: false,
            state: Some("MERGED".to_owned()),
        },
        crate::dep_recheck::named::Dep {
            number: 13,
            repo: None,
            checked: false,
            state: Some("OPEN".to_owned()),
        },
        // A ticked `## Dependencies` entry is never state-looked-up: unknown,
        // not closed, so a fleet resweep leaves it to a later close event.
        crate::dep_recheck::named::Dep {
            number: 14,
            repo: None,
            checked: true,
            state: None,
        },
        // A cross-repo citation is not a local closed number.
        crate::dep_recheck::named::Dep {
            number: 15,
            repo: Some("other/repo".to_owned()),
            checked: false,
            state: Some("MERGED".to_owned()),
        },
    ];
    // 10 is cited twice (prose and named); the result is deduplicated.
    evidence.named.push(crate::dep_recheck::named::Dep {
        number: 10,
        repo: None,
        checked: false,
        state: Some("MERGED".to_owned()),
    });
    assert_eq!(resolved_cited(&evidence), vec![10, 12]);
}
