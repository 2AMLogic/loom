//! Tests for review Apps: a key posting as its own App, and the gate
//! counting that review (#17858).

use super::ratification_markers::{cfg as comments_cfg, ok_runner, Instr, EE_SHA, MKT_SHA};
use crate::champion_hold::ratification::{ChangedFile, Comment};
use crate::role_runner::ratification_app::{Posted, ReviewPost};
use crate::role_runner::ratification_gate::{evaluate_gate, GateVerdict, WaitingOn};
use crate::role_runner::ratification_lane::{
    app_marker, app_review_bodies, keys_marked_with, missing_keys_with, resolve_status,
    resolve_status_in_forms, reviews_for, run_lane_stats_with, AppReviews, CommentSink, Config,
    Form, Key, KeyPost, LanePass, LaneState, MarkerComment, MarkerForm, OpenPr, Outcome, PrSource,
    Review, ReviewApps, TickOutcome, Unread,
};
use crate::role_runner::ratification_settled::PrAt;
use crate::role_runner::{RoleInvocationRunner, RoleTickOutcome};
use serde_json::json;
use std::cell::{Cell, RefCell};

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const EE_APP: u64 = 11_111;
const MKT_APP: u64 = 22_222;
const BLOCK: &str = "o/r#7";

/// The effective-config document of an enabled lane, with `reviewApps` under
/// `counts` when given: both keys get an endpoint and their App's account id.
fn doc(counts: Option<&str>) -> serde_json::Value {
    let mut lane = json!({
        "enabled": true,
        "ee": {"repo": "k/i", "path": "ee.md", "commit": EE_SHA},
        "market": {"repo": "k/i", "path": "market.md", "commit": MKT_SHA}
    });
    if let Some(counts) = counts {
        lane["reviewApps"] = json!({
            "counts": counts,
            "ee": {"endpoint": "https://ratify-ee.example.internal/v1/review", "accountId": EE_APP},
            "market": {
                "endpoint": "https://ratify-market.example.internal/v1/review",
                "accountId": MKT_APP,
                "headersFile": "/etc/loom/ratify-market.headers",
                "headersOrigin": "https://ratify-market.example.internal"
            }
        });
    }
    json!({"ratificationLane": lane})
}

fn config(counts: Option<&str>) -> Config {
    Config::from_effective(&doc(counts))
}

fn apps(counts: &str) -> ReviewApps {
    let apps = config(Some(counts)).apps;
    assert_eq!(apps.form.wire(), counts);
    apps
}

/// The canonical marker line a key's review opens with.
fn marker(key: &str, verdict: &str, sha: &str, block: &str) -> String {
    format!(
        "<!-- RATIFY-KEY: {key} verdict={verdict} block={block} sha={sha} \
         reviewer=ratification-{key} date=2026-12-28T10:00:00Z -->"
    )
}

/// A review body as the lane sends it to an endpoint: the marker line, the
/// posting header, the verdict, the review.
fn body(key: &str, verdict: &str, sha: &str, block: &str) -> String {
    format!(
        "{}\nreviewer=ratification-{key}\nReviewed head: {sha}\n\nVerdict:\n\nThe review.\n",
        marker(key, verdict, sha, block)
    )
}

/// A formal review as the REST listing reports it.
fn review(
    id: u64,
    account: u64,
    login: &str,
    commit: &str,
    state: &str,
    submitted: &str,
    body: String,
) -> Review {
    let row = json!({
        "id": id,
        "user": {"login": login, "id": account, "type": "Bot"},
        "body": body,
        "state": state,
        "commit_id": commit,
        "submitted_at": submitted,
        "html_url": format!("https://example/o/r/pull/7#pullrequestreview-{id}")
    });
    Review::from_record(&row).unwrap()
}

fn ee_review(id: u64, verdict: &str, commit: &str, state: &str, submitted: &str) -> Review {
    review(
        id,
        EE_APP,
        "ratify-ee[bot]",
        commit,
        state,
        submitted,
        body("ee", verdict, commit, BLOCK),
    )
}

fn market_review(id: u64, verdict: &str, commit: &str, state: &str, submitted: &str) -> Review {
    review(
        id,
        MKT_APP,
        "ratify-market[bot]",
        commit,
        state,
        submitted,
        body("market", verdict, commit, BLOCK),
    )
}

fn comment(id: u64, text: &str) -> MarkerComment {
    MarkerComment::from_record(&json!({
        "id": id,
        "created_at": "2026-12-28T09:00:00Z",
        "html_url": format!("https://example/o/r/pull/7#issuecomment-{id}"),
        "user": {"login": "loom-fleet-dispatch[bot]"},
        "body": text
    }))
    .unwrap()
}

fn resolved(
    apps: &ReviewApps,
    comments: &[MarkerComment],
    reviews: Result<&[Review], &str>,
) -> Result<crate::role_runner::ratification_lane::LaneStatus, String> {
    resolve_status_in_forms(apps, HEAD, "o/r", 7, comments, reviews)
}

fn waiting(key: Key, verdict: Option<&str>) -> WaitingOn {
    WaitingOn::Key {
        key,
        verdict: verdict.map(str::to_string),
    }
}

// ---- the setting -------------------------------------------------------------

#[test]
fn without_the_setting_nothing_changes() {
    let cfg = config(None);
    assert!(cfg.enabled);
    assert_eq!(cfg.apps, ReviewApps::default());
    assert_eq!(cfg.apps.form, Form::Comments);
    assert!(!cfg.apps.reads_reviews());
    for key in [Key::Ee, Key::Market] {
        assert_eq!(cfg.apps.posted_form(key), MarkerForm::Comment);
        assert!(cfg.apps.app(key).is_none());
    }
    // An empty or null block is the default too.
    for lane in [
        json!({"enabled": true, "ee": {"repo": "k/i", "path": "ee.md", "commit": EE_SHA}, "market": {"repo": "k/i", "path": "market.md", "commit": MKT_SHA}, "reviewApps": {}}),
        json!({"enabled": true, "ee": {"repo": "k/i", "path": "ee.md", "commit": EE_SHA}, "market": {"repo": "k/i", "path": "market.md", "commit": MKT_SHA}, "reviewApps": null}),
    ] {
        let cfg = Config::from_effective(&json!({"ratificationLane": lane}));
        assert!(cfg.enabled && cfg.apps == ReviewApps::default(), "{lane}");
    }
}

#[test]
fn each_well_formed_counts_setting_parses_and_each_malformed_block_turns_the_lane_off() {
    for counts in ["either", "reviews"] {
        let cfg = config(Some(counts));
        assert!(cfg.enabled, "{counts}");
        assert_eq!(cfg.apps.form.wire(), counts);
        assert_eq!(cfg.apps.ee.as_ref().unwrap().account_id, EE_APP);
        assert_eq!(cfg.apps.market.as_ref().unwrap().account_id, MKT_APP);
        assert_eq!(
            cfg.apps.market.as_ref().unwrap().headers_file.as_deref(),
            Some(std::path::Path::new("/etc/loom/ratify-market.headers"))
        );
        assert_eq!(cfg.apps.posted_form(Key::Ee), MarkerForm::Review);
    }
    // `comments` with the Apps left out: comment markers alone count.
    let mut plain = doc(Some("comments"));
    plain["ratificationLane"]["reviewApps"] = json!({"counts": "comments"});
    let cfg = Config::from_effective(&plain);
    assert!(cfg.enabled);
    assert_eq!(cfg.apps.form, Form::Comments);
    assert!(cfg.apps.ee.is_none() && cfg.apps.market.is_none());
    assert_eq!(cfg.apps.posted_form(Key::Ee), MarkerForm::Comment);
    // `reviews` with only the counts key parses as comment-only.
    let lane = json!({"ratificationLane": {
        "enabled": true,
        "ee": {"repo": "k/i", "path": "ee.md", "commit": EE_SHA},
        "market": {"repo": "k/i", "path": "market.md", "commit": MKT_SHA},
        "reviewApps": {"counts": "reviews"}
    }});
    assert!(!Config::from_effective(&lane).enabled, "reviews without Apps");
    // An App while only comments count could never complete its key.
    let mut bad = doc(Some("either"));
    bad["ratificationLane"]["reviewApps"]["counts"] = json!("comments");
    assert!(!Config::from_effective(&bad).enabled, "an App under comments");
    // One key's App missing under `reviews`.
    let mut bad = doc(Some("reviews"));
    bad["ratificationLane"]["reviewApps"]
        .as_object_mut()
        .unwrap()
        .remove("market");
    assert!(!Config::from_effective(&bad).enabled, "one App under reviews");
    // A malformed App, an unknown token, a non-object block.
    let mut bad = doc(Some("either"));
    bad["ratificationLane"]["reviewApps"]["ee"]["accountId"] = json!(0);
    assert!(!Config::from_effective(&bad).enabled, "accountId 0");
    let mut bad = doc(Some("either"));
    bad["ratificationLane"]["reviewApps"]["ee"]["endpoint"] = json!(" ");
    assert!(!Config::from_effective(&bad).enabled, "blank endpoint");
    let mut bad = doc(Some("either"));
    bad["ratificationLane"]["reviewApps"]["counts"] = json!("both");
    assert!(!Config::from_effective(&bad).enabled, "unknown counts");
    let bad = json!({"ratificationLane": {
        "enabled": true,
        "ee": {"repo": "k/i", "path": "ee.md", "commit": EE_SHA},
        "market": {"repo": "k/i", "path": "market.md", "commit": MKT_SHA},
        "reviewApps": "either"
    }});
    assert!(!Config::from_effective(&bad).enabled, "a non-object block");
    // `either` may give one key an App and leave the other on comments.
    let mut partial = doc(Some("either"));
    partial["ratificationLane"]["reviewApps"]
        .as_object_mut()
        .unwrap()
        .remove("market");
    let cfg = Config::from_effective(&partial);
    assert!(cfg.enabled);
    assert!(cfg.apps.market.is_none() && cfg.apps.ee.is_some());
}

#[test]
fn the_apps_block_is_read_wherever_keys_are_read_even_where_the_lane_is_off() {
    let effective = json!({"ratificationLane": {
        "enabled": false,
        "reviewApps": {"counts": "reviews", "ee": {"endpoint": "https://a.example/v1", "accountId": EE_APP}, "market": {"endpoint": "https://b.example/v1", "accountId": MKT_APP}}
    }});
    assert!(!Config::from_effective(&effective).enabled);
    let apps = ReviewApps::from_effective(&effective).unwrap();
    assert_eq!(apps.form, Form::Reviews);
    assert_eq!(apps.app(Key::Ee).unwrap().account_id, EE_APP);
    // An explicit but unusable policy cannot authorize comment approvals.
    let refused = json!({"ratificationLane": {"reviewApps": {"counts": "reviews"}}});
    assert!(ReviewApps::from_effective(&refused).is_err());
    assert_eq!(ReviewApps::from_effective(&json!({})).unwrap(), ReviewApps::default());
}

// ---- reading -------------------------------------------------------------------

#[test]
fn only_the_configured_apps_review_at_the_head_with_its_marker_counts() {
    let reviews = apps("reviews");
    let nobody = || -> Vec<Review> { Vec::new() };
    // Nothing but comments: a comment marker marks nothing in App-only mode.
    let comments = vec![
        comment(1, &body("ee", "approve", HEAD, BLOCK)),
        comment(2, &body("market", "competitive", HEAD, BLOCK)),
    ];
    let status = resolved(&reviews, &comments, Ok(&nobody())).unwrap();
    assert!(status.ee.effective.is_none() && status.market.effective.is_none());
    assert!(status.ee.superseded.is_empty(), "comment markers are not even superseded");
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![waiting(Key::Ee, None), waiting(Key::Market, None)])
    );

    // The right App, head and marker: both keys, and the gate passes.
    let both = vec![
        ee_review(10, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
        market_review(11, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
    ];
    let status = resolved(&reviews, &[], Ok(&both)).unwrap();
    let (ee, market) =
        (status.ee.effective.as_ref().unwrap(), status.market.effective.as_ref().unwrap());
    assert_eq!(
        (ee.form, ee.comment_id, ee.verdict.as_deref()),
        (MarkerForm::Review, 10, Some("approve"))
    );
    assert_eq!(ee.url, "https://example/o/r/pull/7#pullrequestreview-10");
    assert_eq!(ee.reviewer.as_deref(), Some("ratification-ee"));
    assert_eq!(market.verdict.as_deref(), Some("competitive"));
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);

    // An ee review from the market App, or the reverse, counts for neither.
    let swapped = vec![
        review(
            20,
            MKT_APP,
            "ratify-market[bot]",
            HEAD,
            "APPROVED",
            "2026-12-28T10:00:00Z",
            body("ee", "approve", HEAD, BLOCK),
        ),
        review(
            21,
            EE_APP,
            "ratify-ee[bot]",
            HEAD,
            "APPROVED",
            "2026-12-28T10:01:00Z",
            body("market", "competitive", HEAD, BLOCK),
        ),
    ];
    let status = resolved(&reviews, &[], Ok(&swapped)).unwrap();
    assert!(status.ee.effective.is_none() && status.market.effective.is_none());

    // A review by the shared bot — the account that posts comments — is
    // no review of a key, whatever its body says.
    let shared = vec![
        review(
            30,
            99_999,
            "loom-fleet-dispatch[bot]",
            HEAD,
            "APPROVED",
            "2026-12-28T10:00:00Z",
            body("ee", "approve", HEAD, BLOCK),
        ),
        review(
            31,
            99_999,
            "loom-fleet-dispatch[bot]",
            HEAD,
            "APPROVED",
            "2026-12-28T10:01:00Z",
            body("market", "competitive", HEAD, BLOCK),
        ),
    ];
    let status = resolved(&reviews, &[], Ok(&shared)).unwrap();
    assert!(status.ee.effective.is_none() && status.market.effective.is_none());
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![waiting(Key::Ee, None), waiting(Key::Market, None)])
    );

    // The right App at the head, with no marker, or one for another PR.
    let stray = vec![
        review(
            40,
            EE_APP,
            "ratify-ee[bot]",
            HEAD,
            "APPROVED",
            "2026-12-28T10:00:00Z",
            "lgtm".into(),
        ),
        review(
            41,
            MKT_APP,
            "ratify-market[bot]",
            HEAD,
            "APPROVED",
            "2026-12-28T10:01:00Z",
            body("market", "competitive", HEAD, "o/other#7"),
        ),
    ];
    let status = resolved(&reviews, &[], Ok(&stray)).unwrap();
    assert!(status.ee.effective.is_none() && status.market.effective.is_none());

    // A non-approving verdict is still the key's word: the Doctor route
    // and the thrash bound read it off the effective marker.
    let rejected = vec![
        ee_review(50, "request-changes", HEAD, "CHANGES_REQUESTED", "2026-12-28T10:00:00Z"),
        market_review(51, "escalate", HEAD, "COMMENTED", "2026-12-28T10:01:00Z"),
    ];
    let status = resolved(&reviews, &[], Ok(&rejected)).unwrap();
    assert_eq!(
        status.ee.effective.as_ref().unwrap().verdict.as_deref(),
        Some("request-changes")
    );
    assert_eq!(status.market.effective.as_ref().unwrap().verdict.as_deref(), Some("escalate"));
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![
            waiting(Key::Ee, Some("request-changes")),
            waiting(Key::Market, Some("escalate"))
        ])
    );
}

#[test]
fn a_review_on_an_older_head_or_a_dismissed_one_does_not_count() {
    let reviews = apps("reviews");
    let status = resolved(
        &reviews,
        &[],
        Ok(&[
            ee_review(10, "approve", OLD, "APPROVED", "2026-12-28T10:00:00Z"),
            market_review(11, "competitive", OLD, "APPROVED", "2026-12-28T10:01:00Z"),
        ][..]),
    )
    .unwrap();
    assert!(status.ee.effective.is_none() && status.market.effective.is_none());

    // A marker whose `sha=` is not the review's own commit is no marker.
    let mismatched = vec![review(
        12,
        EE_APP,
        "ratify-ee[bot]",
        HEAD,
        "APPROVED",
        "2026-12-28T10:00:00Z",
        body("ee", "approve", OLD, BLOCK),
    )];
    assert!(resolved(&reviews, &[], Ok(&mismatched))
        .unwrap()
        .ee
        .effective
        .is_none());

    let dismissed = vec![
        ee_review(10, "approve", HEAD, "DISMISSED", "2026-12-28T10:00:00Z"),
        market_review(11, "competitive", HEAD, "DISMISSED", "2026-12-28T10:01:00Z"),
    ];
    let status = resolved(&reviews, &[], Ok(&dismissed)).unwrap();
    assert!(status.ee.effective.is_none() && status.market.effective.is_none());
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![waiting(Key::Ee, None), waiting(Key::Market, None)])
    );
}

#[test]
fn the_newest_review_at_a_head_decides_and_a_dismissed_one_hides_what_is_under_it() {
    let reviews = apps("reviews");
    // An approval, then a rejection: the newest decides.
    let later_rejection = vec![
        ee_review(10, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
        ee_review(11, "request-changes", HEAD, "CHANGES_REQUESTED", "2026-12-28T10:05:00Z"),
        market_review(12, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
    ];
    let status = resolved(&reviews, &[], Ok(&later_rejection)).unwrap();
    assert_eq!(status.ee.effective.as_ref().unwrap().comment_id, 11);
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![waiting(Key::Ee, Some("request-changes"))])
    );
    // A rejection, then an approval.
    let later_approval = vec![
        ee_review(20, "request-changes", HEAD, "CHANGES_REQUESTED", "2026-12-28T10:00:00Z"),
        ee_review(21, "approve", HEAD, "APPROVED", "2026-12-28T10:05:00Z"),
        market_review(22, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
    ];
    let status = resolved(&reviews, &[], Ok(&later_approval)).unwrap();
    assert_eq!(status.ee.effective.as_ref().unwrap().verdict.as_deref(), Some("approve"));
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);
    // Equal times: the newer id decides.
    let tie = vec![
        ee_review(30, "request-changes", HEAD, "CHANGES_REQUESTED", "2026-12-28T10:00:00Z"),
        ee_review(31, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
        market_review(32, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
    ];
    assert_eq!(
        resolved(&reviews, &[], Ok(&tie))
            .unwrap()
            .ee
            .effective
            .unwrap()
            .comment_id,
        31
    );

    // Dismissing the newest review never exposes the approval under it.
    let dismissed_rejection = vec![
        ee_review(40, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
        ee_review(41, "request-changes", HEAD, "DISMISSED", "2026-12-28T10:05:00Z"),
        market_review(42, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
    ];
    let status = resolved(&reviews, &[], Ok(&dismissed_rejection)).unwrap();
    assert!(
        status.ee.effective.is_none(),
        "a dismissed newest review hides the older approval"
    );
    assert_eq!(evaluate_gate(&status), GateVerdict::Hold(vec![waiting(Key::Ee, None)]));
    // A review at another head does not decide this one.
    let elsewhere = vec![
        ee_review(50, "approve", OLD, "DISMISSED", "2026-12-28T09:00:00Z"),
        ee_review(51, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
        market_review(52, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
    ];
    assert_eq!(
        evaluate_gate(&resolved(&reviews, &[], Ok(&elsewhere)).unwrap()),
        GateVerdict::Pass
    );
    // `app_marker` is that rule on its own.
    let app = reviews.app(Key::Ee).unwrap();
    assert!(app_marker(app, Key::Ee, &dismissed_rejection, HEAD, BLOCK).is_none());
    assert!(
        app_marker(app, Key::Ee, &later_approval, HEAD, BLOCK)
            .unwrap()
            .0
            .verdict
            .as_deref()
            == Some("approve")
    );
}

#[test]
fn either_mode_lets_the_app_review_decide_and_keeps_the_comment_as_superseded() {
    let either = apps("either");
    // A comment marker alone still counts.
    let comments = vec![
        comment(1, &body("ee", "approve", HEAD, BLOCK)),
        comment(2, &body("market", "competitive", HEAD, BLOCK)),
    ];
    let status = resolved(&either, &comments, Ok(&[])).unwrap();
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);
    assert_eq!(status.ee.effective.as_ref().unwrap().form, MarkerForm::Comment);

    // Both at the head: the App review decides, whichever came later and
    // whatever each says; the comment marker is superseded, not lost.
    let both = vec![
        ee_review(10, "request-changes", HEAD, "CHANGES_REQUESTED", "2026-12-28T09:30:00Z"),
        market_review(11, "competitive", HEAD, "APPROVED", "2026-12-28T09:30:00Z"),
    ];
    let status = resolved(&either, &comments, Ok(&both)).unwrap();
    let ee = &status.ee;
    assert_eq!(ee.effective.as_ref().unwrap().form, MarkerForm::Review);
    assert_eq!(ee.effective.as_ref().unwrap().verdict.as_deref(), Some("request-changes"));
    assert_eq!(ee.superseded.len(), 1);
    assert_eq!((ee.superseded[0].form, ee.superseded[0].comment_id), (MarkerForm::Comment, 1));
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![waiting(Key::Ee, Some("request-changes"))])
    );
    // A dismissed App review decides too: that the key has no review, so
    // the comment under it does not come back.
    let dismissed = vec![
        ee_review(10, "approve", HEAD, "DISMISSED", "2026-12-28T09:30:00Z"),
        market_review(11, "competitive", HEAD, "APPROVED", "2026-12-28T09:30:00Z"),
    ];
    let status = resolved(&either, &comments, Ok(&dismissed)).unwrap();
    assert!(status.ee.effective.is_none());
    assert_eq!(status.ee.superseded.len(), 1);

    // A key with no App configured in `either` counts its comments only.
    let partial = ReviewApps {
        form: Form::Either,
        ee: either.ee.clone(),
        market: None,
    };
    let status = resolved(&partial, &[], Ok(&both)).unwrap();
    assert!(status.market.effective.is_none(), "no App for market: its review is nobody's");
    assert!(status.ee.effective.is_some());

    // The selection rule reads the same forms.
    let raw: Vec<Comment> = comments
        .iter()
        .map(|c| Comment::new("bot[bot]", &c.body))
        .collect();
    assert_eq!(keys_marked_with(&either, &raw, &both, HEAD, BLOCK), vec![Key::Ee, Key::Market]);
    assert_eq!(keys_marked_with(&either, &[], &both, HEAD, BLOCK), vec![Key::Ee, Key::Market]);
    assert_eq!(keys_marked_with(&either, &raw, &[], HEAD, BLOCK), vec![Key::Ee, Key::Market]);
    assert_eq!(
        missing_keys_with(&partial, &[], Ok(&both), HEAD, BLOCK).unwrap(),
        vec![Key::Market]
    );
}

#[test]
fn an_unsubmitted_draft_is_left_out_and_a_malformed_record_makes_the_listing_unreadable() {
    let row = |id: u64, state: &str, submitted: &str| {
        json!({
            "id": id,
            "user": {"login": "ratify-ee[bot]", "id": EE_APP, "type": "Bot"},
            "body": body("ee", "approve", HEAD, BLOCK),
            "state": state,
            "commit_id": HEAD,
            "submitted_at": submitted,
            "html_url": format!("https://example/o/r/pull/7#pullrequestreview-{id}")
        })
    };
    // A pending draft (no submission time) is no word; it does not make
    // the history unreadable.
    let reviews = Review::from_listing(&[
        row(1, "PENDING", ""),
        row(2, "APPROVED", "2026-12-28T10:00:00Z"),
    ])
    .unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].id, 2);
    // A submitted review without what the gate judges on does.
    for broken in [
        json!({"id": 3, "state": "APPROVED", "commit_id": HEAD}),
        {
            let mut r = row(3, "APPROVED", "2026-12-28T10:00:00Z");
            r["user"] = json!({"login": "x"});
            r
        },
        {
            let mut r = row(3, "APPROVED", "2026-12-28T10:00:00Z");
            r["commit_id"] = json!("abc");
            r
        },
    ] {
        assert!(Review::from_listing(std::slice::from_ref(&broken)).is_none(), "{broken}");
    }
    assert!(Review::from_listing(&[]).unwrap().is_empty());
}

#[test]
fn an_unread_review_history_is_unknown_under_the_settings_and_ignored_without() {
    let unread = Err("listing did not parse");
    let comments = vec![
        comment(1, &body("ee", "approve", HEAD, BLOCK)),
        comment(2, &body("market", "competitive", HEAD, BLOCK)),
    ];
    for form in ["either", "reviews"] {
        let err = resolved(&apps(form), &comments, unread).unwrap_err();
        assert_eq!(err, "listing did not parse", "{form}");
    }
    // Without the setting the history is not looked at at all, and the
    // comment markers decide exactly as `resolve_status` reads them.
    let status = resolved(&ReviewApps::default(), &comments, unread).unwrap();
    assert_eq!(status, resolve_status(HEAD, "o/r", 7, &comments));
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);
    let raw: Vec<Comment> = comments
        .iter()
        .map(|c| Comment::new("bot[bot]", &c.body))
        .collect();
    assert!(missing_keys_with(&apps("reviews"), &raw, unread, HEAD, BLOCK).is_err());
    assert_eq!(
        missing_keys_with(&ReviewApps::default(), &raw, unread, HEAD, BLOCK).unwrap(),
        Vec::<Key>::new()
    );
}

/// #17857's relax-after-measured-FAIL check reads the ee review's body
/// wherever it stands: an ee App review that classifies its own case
/// `relax-after-fail` holds a market `not-applicable` exactly as a comment
/// does.
#[test]
fn a_relax_after_fail_ee_app_review_holds_a_market_not_applicable() {
    let reviews = apps("reviews");
    let relaxed = review(
        60,
        EE_APP,
        "ratify-ee[bot]",
        HEAD,
        "APPROVED",
        "2026-12-28T10:00:00Z",
        format!(
            "{}\nreviewer=ratification-ee\nReviewed head: {HEAD}\n\nVerdict:\n\nEE classification: relax-after-fail — the comparator offset was relaxed after the measured FAIL.\n",
            marker("ee", "approve", HEAD, BLOCK)
        ),
    );
    let status = resolved(
        &reviews,
        &[],
        Ok(&[
            relaxed,
            market_review(61, "not-applicable", HEAD, "COMMENTED", "2026-12-28T10:01:00Z"),
        ]),
    )
    .unwrap();
    assert_eq!(
        status.ee.effective.as_ref().unwrap().ee_classification,
        crate::role_runner::ratification_lane::EeClassification::RelaxAfterFail
    );
    assert_eq!(evaluate_gate(&status), GateVerdict::Hold(vec![WaitingOn::RelaxAfterFail]));
    // An unflagged ee App review beside a `not-applicable` whose review
    // carries its row list passes, as the comment form does.
    let plain = ee_review(62, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z");
    let rows = review(
        63,
        MKT_APP,
        "ratify-market[bot]",
        HEAD,
        "COMMENTED",
        "2026-12-28T10:01:00Z",
        format!(
            "{}\nreviewer=ratification-market\nReviewed head: {HEAD}\n\nVerdict:\n\n**Overall verdict:** not-applicable\n\nOut-of-scope rows\n\n| Row | Why |\n| --- | --- |\n| specs/x.md | an internal rename; nothing a buyer sees |\n",
            marker("market", "not-applicable", HEAD, BLOCK)
        ),
    );
    let status = resolved(&reviews, &[], Ok(&[plain, rows])).unwrap();
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);
}

#[test]
fn the_review_bodies_a_thread_reader_weighs_are_the_ones_the_gate_counts() {
    let reviews = apps("either");
    let all = vec![
        ee_review(10, "approve", HEAD, "APPROVED", "2026-12-28T10:05:00Z"),
        ee_review(11, "request-changes", OLD, "CHANGES_REQUESTED", "2026-12-28T09:00:00Z"),
        ee_review(12, "escalate", OLD, "CHANGES_REQUESTED", "2026-12-28T09:30:00Z"),
        market_review(14, "competitive", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
        market_review(15, "competitive", OLD, "APPROVED", "2026-12-28T09:00:00Z"),
        review(
            16,
            99_999,
            "loom-fleet-dispatch[bot]",
            HEAD,
            "APPROVED",
            "2026-12-28T10:06:00Z",
            body("ee", "approve", HEAD, BLOCK),
        ),
    ];
    let bodies = app_review_bodies(&reviews, &all, BLOCK);
    // The reviews behind each App's word, oldest first: at OLD the earlier ee
    // review (11) stays, so the run's start is known; the shared bot's review
    // (16) is nobody's.
    assert_eq!(
        bodies
            .iter()
            .map(|(at, body)| (
                at.to_rfc3339(),
                body.contains("pullrequestreview"),
                body.contains("escalate"),
                body.contains("request-changes")
            ))
            .collect::<Vec<_>>(),
        vec![
            ("2026-12-28T09:00:00+00:00".to_string(), false, false, true), // ee 11 at OLD
            ("2026-12-28T09:00:00+00:00".to_string(), false, false, false), // market 15
            ("2026-12-28T09:30:00+00:00".to_string(), false, true, false), // ee 12 at OLD
            ("2026-12-28T10:00:00+00:00".to_string(), false, false, false), // market 14
            ("2026-12-28T10:05:00+00:00".to_string(), false, false, false), // ee 10 at HEAD
        ]
    );
    assert!(bodies
        .iter()
        .all(|(_, b)| b.lines().all(|l| !l.contains("review 16"))));
    assert_eq!(bodies.len(), 5);
    assert!(app_review_bodies(&ReviewApps::default(), &all, BLOCK).is_empty());
    assert!(
        app_review_bodies(&reviews, &all, "o/other#7").is_empty(),
        "every marker names o/r#7"
    );
}

#[test]
fn a_restated_or_tied_app_rejection_keeps_the_cap_record_standing() {
    use crate::champion_hold::{review_thrash, DOCTOR_CYCLE_CAP_MARKER};
    let cap = json!({"body": DOCTOR_CYCLE_CAP_MARKER, "created_at": "2026-12-28T10:00:00Z"});
    let due = |last: &[&str]| {
        let mut all = vec![ee_review(
            1,
            "request-changes",
            OLD,
            "CHANGES_REQUESTED",
            "2026-12-28T09:00:00Z",
        )];
        for (id, at) in (2..).zip(last) {
            all.push(ee_review(id, "request-changes", HEAD, "CHANGES_REQUESTED", at));
        }
        let history = AppReviews {
            apps: apps("reviews"),
            reviews: all,
        }
        .verdict_records(std::slice::from_ref(&cap), BLOCK);
        let bodies = crate::comment_trust::records::bodies(&history);
        let reading = review_thrash::read_for_pr(&bodies, 2, Some(BLOCK));
        assert!(reading.thrash.is_some(), "{bodies:?}");
        reading.record_due
    };
    assert!(
        !due(&["2026-12-28T09:30:00Z", "2026-12-28T10:30:00Z"]),
        "restated after the record"
    );
    assert!(!due(&["2026-12-28T10:00:00Z"]), "tied with the record");
    assert!(due(&["2026-12-28T10:00:01Z"]), "completed after the record");
}

#[test]
fn a_legacy_app_review_cannot_complete_a_key() {
    let apps = apps("either");
    let mut review = ee_review(10, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z");
    review.body = format!("<!-- ratify:key=ee sha={HEAD} -->");
    let rows = [review];
    let comments = [Comment::new("fleet", &body("ee", "approve", HEAD, BLOCK))];
    assert!(missing_keys_with(&apps, &comments, Ok(&rows), HEAD, BLOCK)
        .unwrap()
        .contains(&Key::Ee));
    assert!(app_marker(apps.app(Key::Ee).unwrap(), Key::Ee, &rows, HEAD, BLOCK).is_none());
}

// ---- the lane ----------------------------------------------------------------------

/// A forge whose comment and review reads are whatever a test seeds, and
/// which counts how often each was asked for.
struct Forge {
    comments: Vec<Comment>,
    reviews: Result<Vec<Review>, String>,
    comment_reads: Cell<u32>,
    review_reads: Cell<u32>,
    /// What the forge answers once it has read the history `switch_after`
    /// times: a review that lands while the pass runs.
    later: Option<(u32, Result<Vec<Review>, String>)>,
}

impl Forge {
    fn new(reviews: Result<Vec<Review>, String>) -> Self {
        Forge {
            comments: Vec::new(),
            reviews,
            comment_reads: Cell::new(0),
            review_reads: Cell::new(0),
            later: None,
        }
    }

    /// The same forge once a review lands after the history was read
    /// `after` times.
    fn then(mut self, after: u32, reviews: Result<Vec<Review>, String>) -> Self {
        self.later = Some((after, reviews));
        self
    }
}

impl PrSource for Forge {
    fn open_prs(&self) -> Vec<OpenPr> {
        vec![OpenPr {
            number: 7,
            author: Some("alice".into()),
            head_sha: HEAD.into(),
            base_ref: Some("main".into()),
            updated_at: Some("2026-12-28T10:00:00Z".into()),
        }]
    }
    fn nwo(&self) -> Option<&str> {
        Some("o/r")
    }
    fn files(
        &self,
        _at: PrAt<'_>,
        _hold: &crate::champion_hold::ratification::Config,
    ) -> Result<Vec<ChangedFile>, String> {
        Ok(vec![ChangedFile {
            filename: "ratification/requests/a.md".into(),
            previous_filename: None,
            status: "added".into(),
            head_content: Some("Ratified only on operator merge.".into()),
        }])
    }
    fn trusted_comments(&self, _pr: u64) -> Result<Vec<Comment>, String> {
        self.comment_reads.set(self.comment_reads.get() + 1);
        Ok(self.comments.clone())
    }
    fn reviews(&self, _pr: u64) -> Result<Vec<Review>, String> {
        let reads = self.review_reads.get();
        self.review_reads.set(reads + 1);
        match &self.later {
            Some((after, later)) if reads >= *after => later.clone(),
            _ => self.reviews.clone(),
        }
    }
}

/// A sink that records comments and answers each App post as told.
#[derive(Default)]
struct AppSink {
    comments: RefCell<Vec<String>>,
    app_posts: RefCell<Vec<serde_json::Value>>,
    answer: Option<Result<Posted, crate::role_runner::ratification_app::PostError>>,
}

impl CommentSink for AppSink {
    fn post(&self, _pr: u64, body: &str) -> Result<(), String> {
        self.comments.borrow_mut().push(body.to_string());
        Ok(())
    }
    fn post_review(
        &self,
        _app: &crate::role_runner::ratification_lane::App,
        review: &ReviewPost<'_>,
    ) -> Result<Posted, crate::role_runner::ratification_app::PostError> {
        self.app_posts
            .borrow_mut()
            .push(serde_json::to_value(review).unwrap());
        self.answer.unwrap_or(Ok(Posted::Posted))
    }
}

fn run_pass(
    cfg: &Config,
    forge: &Forge,
    sink: &AppSink,
    runner: &mut dyn RoleInvocationRunner,
) -> LanePass {
    let memory = std::sync::Mutex::default();
    run_lane_stats_with(
        cfg,
        Some("lane-session-1"),
        "o/r",
        forge,
        &Instr { fail_market: false },
        sink,
        runner,
        &LaneState {
            memory: &memory,
            ledger: None,
            clock: &chrono::Utc::now,
        },
    )
}

fn outcomes(pass: &LanePass) -> Vec<(Key, KeyPost)> {
    pass.results
        .iter()
        .flat_map(|(_, keys)| keys.clone())
        .collect()
}

#[test]
fn a_key_with_an_app_posts_as_that_apps_review_and_never_as_a_comment() {
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(Vec::new()));
    let sink = AppSink::default();
    let mut runner = ok_runner();
    let pass = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 2);
    assert_eq!(
        outcomes(&pass),
        vec![(Key::Ee, KeyPost::Posted), (Key::Market, KeyPost::Posted)]
    );
    assert!(sink.comments.borrow().is_empty(), "nothing was posted as a comment");
    let posts = sink.app_posts.borrow();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0]["key"], "ee");
    assert_eq!(posts[0]["verdict"], "approve");
    assert_eq!(posts[0]["event"], "APPROVED");
    assert_eq!(posts[0]["repo"], "o/r");
    assert_eq!(posts[0]["pr"], 7);
    assert_eq!(posts[0]["commit"], HEAD);
    assert_eq!(posts[0]["session"], "lane-session-1");
    let text = posts[0]["body"].as_str().unwrap();
    assert!(
        text.starts_with(&format!(
            "<!-- RATIFY-KEY: ee verdict=approve block={BLOCK} sha={HEAD} reviewer=ratification-ee date="
        )),
        "{text}"
    );
    assert!(text.contains("\nReviewed head: 0123456789abcdef0123456789abcdef01234567\n\nVerdict:\n\n## EE-key review:"), "{text}");
    assert!(!text.contains("Review part 1/"), "one review carries the whole text: {text}");
    assert_eq!(posts[1]["key"], "market");
    assert_eq!(posts[1]["event"], "APPROVED");
    // The forge saw its review history read once beside each comment read
    // (selection, the pre-dispatch re-check and each key's post-time
    // re-read), and the reviews read beside a thread read are shared by
    // the caller that asks for them right after.
    assert_eq!(forge.review_reads.get(), forge.comment_reads.get());
    assert_eq!(forge.comment_reads.get(), 4, "selection, re-check, two post-time re-reads");
    let tick = TickOutcome::from_pass(&pass);
    assert_eq!((tick.posted, tick.withheld, tick.reason), (2, 0, "ran"));
}

#[test]
fn each_verdict_is_sent_with_the_event_that_means_what_it_says() {
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(Vec::new()));
    let sink = AppSink::default();
    let mut runner = ReviewRunner {
        outputs: vec![
            (Key::Ee, "## EE-key review: x\n\n**Overall verdict:** request-changes, the reset is wrong.\n".into()),
            (Key::Market, "## Market-key review: x\n\n**Overall verdict:** escalate, the price is unknown.\n".into()),
        ],
        last: Cell::new(None),
    };
    run_pass(&cfg, &forge, &sink, &mut runner);
    let posts = sink.app_posts.borrow();
    assert_eq!(posts[0]["verdict"], "request-changes");
    assert_eq!(posts[0]["event"], "CHANGES_REQUESTED");
    assert_eq!(posts[1]["verdict"], "escalate");
    assert_eq!(posts[1]["event"], "COMMENTED");
}

/// A runner whose sessions write the given reviews, by key.
struct ReviewRunner {
    outputs: Vec<(Key, String)>,
    last: Cell<Option<Key>>,
}

impl RoleInvocationRunner for ReviewRunner {
    fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
        self.last.set(Some(if role == "ratification-market" {
            Key::Market
        } else {
            Key::Ee
        }));
        RoleTickOutcome::Success
    }
    fn last_output(&self) -> Option<String> {
        let key = self.last.get().unwrap_or(Key::Ee);
        Some(
            self.outputs
                .iter()
                .find(|(k, _)| *k == key)
                .unwrap()
                .1
                .clone(),
        )
    }
}

#[test]
fn a_long_review_goes_to_the_endpoint_whole_in_one_body() {
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(Vec::new()));
    let sink = AppSink::default();
    let long = format!(
        "## EE-key review: x\n\n**Overall verdict:** approve.\n\n{}",
        "finding. ".repeat(1000)
    );
    let mut runner = ReviewRunner {
        outputs: vec![
            (Key::Ee, long),
            (
                Key::Market,
                "## Market-key review: x\n\n**Overall verdict:** competitive.\n".into(),
            ),
        ],
        last: Cell::new(None),
    };
    let pass = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(
        outcomes(&pass),
        vec![(Key::Ee, KeyPost::Posted), (Key::Market, KeyPost::Posted)]
    );
    let posts = sink.app_posts.borrow();
    let text = posts[0]["body"].as_str().unwrap();
    assert!(text.chars().count() > 9000, "sent whole: {} chars", text.chars().count());
    assert!(text.ends_with("finding.\n"), "whole, trimmed as a comment is: {text}");
    assert!(!text.contains("Review part 1/"), "{text}");
    assert!(sink.comments.borrow().is_empty());
}

#[test]
fn a_failed_app_post_is_withheld_reported_and_counted_never_replaced_by_a_comment() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = crate::role_runner::ratification_attempts::ledger_path(dir.path());
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(Vec::new()));
    let sink = AppSink {
        answer: Some(Err(crate::role_runner::ratification_app::PostError::Http(500))),
        ..AppSink::default()
    };
    let mut runner = ok_runner();
    let memory = std::sync::Mutex::default();
    let (pass, captured) = crate::observability::ops::capture::capture(|| {
        run_lane_stats_with(
            &cfg,
            None,
            "o/r",
            &forge,
            &Instr { fail_market: false },
            &sink,
            &mut runner,
            &LaneState {
                memory: &memory,
                ledger: Some(&ledger),
                clock: &chrono::Utc::now,
            },
        )
    });
    let keys: Vec<_> = captured
        .spans
        .iter()
        .filter(|s| s.name.as_str() == "ratification_lane.key")
        .collect();
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().all(|s| s
        .attributes
        .get("loom.ratification.reason")
        .map(String::as_str)
        == Some("http_500")));
    let outcomes = outcomes(&pass);
    assert_eq!(outcomes.len(), 2);
    for (key, post) in &outcomes {
        assert_eq!(
            *post,
            KeyPost::AppPostFailed(crate::role_runner::ratification_app::PostError::Http(500)),
            "{key:?}"
        );
    }
    assert!(sink.comments.borrow().is_empty(), "never a comment instead");
    assert_eq!(sink.app_posts.borrow().len(), 2);
    // Counted attempts: the cap bounds the retries, as for a refused comment.
    let records = crate::role_runner::ratification_attempts::load(&ledger).unwrap();
    assert_eq!(records.attempts.len(), 2);
    assert!(records.attempts.iter().all(|a| a.class == "post_failed"));
    let tick = TickOutcome::from_pass(&pass);
    assert_eq!((tick.posted, tick.withheld), (0, 2));
    let span = crate::role_runner::ratification_lane::tick_span(
        std::path::Path::new("/fixture"),
        "role_tick",
        &tick,
        chrono::Utc::now(),
    )
    .bounded();
    assert_eq!(
        span.attributes
            .get("loom.ratification.ee.post_failed")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        span.attributes
            .get("loom.ratification.market.post_failed")
            .map(String::as_str),
        Some("1")
    );
}

#[test]
fn a_head_moved_refusal_drops_the_review_and_counts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = crate::role_runner::ratification_attempts::ledger_path(dir.path());
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(Vec::new()));
    let sink = AppSink {
        answer: Some(Ok(Posted::HeadMoved)),
        ..AppSink::default()
    };
    let mut runner = ok_runner();
    let memory = std::sync::Mutex::default();
    let pass = run_lane_stats_with(
        &cfg,
        None,
        "o/r",
        &forge,
        &Instr { fail_market: false },
        &sink,
        &mut runner,
        &LaneState {
            memory: &memory,
            ledger: Some(&ledger),
            clock: &chrono::Utc::now,
        },
    );
    assert_eq!(runner.calls, 2, "the sessions ran");
    assert!(outcomes(&pass).is_empty(), "neither posted nor withheld: nothing to count");
    assert!(sink.comments.borrow().is_empty());
    assert_eq!(
        crate::role_runner::ratification_attempts::load(&ledger)
            .unwrap()
            .attempts
            .len(),
        0,
        "not a failed post"
    );
    let tick = TickOutcome::from_pass(&pass);
    assert_eq!((tick.posted, tick.withheld, tick.superseded), (0, 0, 0));
}

#[test]
fn a_key_complete_by_an_app_review_is_neither_dispatched_nor_posted_again() {
    for form in ["either", "reviews"] {
        let cfg = config(Some(form));
        let forge = Forge::new(Ok(vec![
            ee_review(10, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
            market_review(11, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
        ]));
        let sink = AppSink::default();
        let mut runner = ok_runner();
        let pass = run_pass(&cfg, &forge, &sink, &mut runner);
        assert_eq!(runner.calls, 0, "{form}: both keys complete at the head");
        assert!(outcomes(&pass).is_empty());
        assert!(sink.app_posts.borrow().is_empty() && sink.comments.borrow().is_empty());
        assert_eq!(pass.decisions[0].outcome, Outcome::Complete, "{form}");
    }
    // In `either` the ee App's review completes ee alone: only market runs,
    // and it posts as the market App's review.
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(vec![ee_review(
        10,
        "approve",
        HEAD,
        "APPROVED",
        "2026-12-28T10:00:00Z",
    )]));
    let sink = AppSink::default();
    let mut runner = ok_runner();
    let pass = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 1);
    assert_eq!(outcomes(&pass), vec![(Key::Market, KeyPost::Posted)]);
    assert_eq!(sink.app_posts.borrow().len(), 1);
    // In `reviews` the same comment markers dispatch both keys.
    let cfg = config(Some("reviews"));
    let forge = Forge {
        comments: vec![
            Comment::new("fleet-bot[bot]", &body("ee", "approve", HEAD, BLOCK)),
            Comment::new("fleet-bot[bot]", &body("market", "competitive", HEAD, BLOCK)),
        ],
        ..Forge::new(Ok(Vec::new()))
    };
    let mut runner = ok_runner();
    let _ = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 2);
}

#[test]
fn an_unread_review_history_selects_nothing_and_dispatches_nothing() {
    let cfg = config(Some("either"));
    let forge = Forge::new(Err("listing did not parse".into()));
    let sink = AppSink::default();
    let mut runner = ok_runner();
    let pass = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 0);
    assert_eq!(pass.unreadable, 1);
    assert_eq!(pass.decisions[0].outcome, Outcome::Unreadable(Unread::Reviews));
    assert_eq!(pass.decisions[0].reason(), Some("reviews"));
    assert_eq!(pass.decisions[0].token(), "unreadable");
    assert!(sink.app_posts.borrow().is_empty() && sink.comments.borrow().is_empty());
    assert_eq!(TickOutcome::from_pass(&pass).reason, "degraded");
    // A shed review read withholds nothing and counts nothing: the next
    // pass reads again.
    let shed = format!("no reader: {}", crate::gh_invocation::SHED_MARKER);
    let forge = Forge::new(Err(shed));
    let mut runner = ok_runner();
    let pass = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 0);
    assert_eq!(pass.unreadable, 1);
    // `reviews_for` is the switch: nothing is read without the setting.
    let plain = Forge::new(Err("never asked".into()));
    assert_eq!(
        reviews_for(&ReviewApps::default(), &plain, 7)
            .unwrap()
            .len(),
        0
    );
    assert_eq!(plain.review_reads.get(), 0);
    assert!(reviews_for(&cfg.apps, &plain, 7).is_err());
    assert_eq!(plain.review_reads.get(), 1);
}

#[test]
fn without_the_setting_the_lane_reads_no_review_history() {
    let forge = Forge::new(Err("never asked".into()));
    let sink = AppSink::default();
    let mut runner = ok_runner();
    let pass = run_pass(&comments_cfg(), &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 2);
    assert_eq!(
        outcomes(&pass),
        vec![(Key::Ee, KeyPost::Posted), (Key::Market, KeyPost::Posted)]
    );
    assert_eq!(sink.comments.borrow().len(), 2, "posted as comments, as before");
    assert!(sink.app_posts.borrow().is_empty());
    assert_eq!(forge.review_reads.get(), 0, "no review-history read was added");
}

#[test]
fn a_review_that_lands_while_the_pass_runs_suppresses_the_app_post() {
    // Both keys are missing at selection's read; the market App's review
    // lands before the pre-dispatch re-check, so market runs no session
    // and posts nothing, and ee alone goes to its endpoint.
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(Vec::new())).then(
        1,
        Ok(vec![market_review(
            11,
            "competitive",
            HEAD,
            "APPROVED",
            "2026-12-28T10:01:00Z",
        )]),
    );
    let sink = AppSink::default();
    let mut runner = ok_runner();
    let pass = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 1, "ee alone ran");
    let outcomes = outcomes(&pass);
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                (Key::Market, KeyPost::Superseded(_)),
                (Key::Ee, KeyPost::Posted)
            ]
        ),
        "{outcomes:?}"
    );
    let posts = sink.app_posts.borrow();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["key"], "ee");
    assert!(sink.comments.borrow().is_empty());
}

#[test]
fn a_review_that_lands_during_a_session_suppresses_that_keys_app_post() {
    // ee is missing at selection and at the pre-dispatch re-check; the ee
    // App's review lands while the session runs. The post-time re-read
    // finds the key complete: nothing is posted to the endpoint.
    let cfg = config(Some("either"));
    let forge = Forge::new(Ok(Vec::new())).then(
        2,
        Ok(vec![ee_review(
            10,
            "approve",
            HEAD,
            "APPROVED",
            "2026-12-28T10:00:00Z",
        )]),
    );
    let sink = AppSink::default();
    let mut runner = ok_runner();
    let pass = run_pass(&cfg, &forge, &sink, &mut runner);
    assert_eq!(runner.calls, 2, "both sessions ran");
    let outcomes = outcomes(&pass);
    assert!(
        outcomes
            .iter()
            .any(|(k, p)| *k == Key::Ee && matches!(p, KeyPost::Superseded(_))),
        "{outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|(k, p)| *k == Key::Market && *p == KeyPost::Posted),
        "{outcomes:?}"
    );
    assert_eq!(sink.app_posts.borrow().len(), 1, "only market's review went out");
    assert_eq!(sink.app_posts.borrow()[0]["key"], "market");
    assert!(sink.comments.borrow().is_empty());
}

#[test]
fn kept_app_reviews_keep_the_producing_session_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = crate::role_runner::ratification_attempts::ledger_path(dir.path());
    let cfg = config(Some("reviews"));
    let sink = AppSink::default();
    let run = |session, forge: &Forge, runner: &mut dyn RoleInvocationRunner| {
        run_lane_stats_with(
            &cfg,
            Some(session),
            "o/r",
            forge,
            &Instr { fail_market: false },
            &sink,
            runner,
            &LaneState {
                memory: &Default::default(),
                ledger: Some(&ledger),
                clock: &chrono::Utc::now,
            },
        )
    };
    let shed = format!("read shed: {}", crate::gh_invocation::SHED_MARKER);
    let mut runner = ok_runner();
    run("producing-session", &Forge::new(Ok(vec![])).then(2, Err(shed)), &mut runner);
    assert_eq!(runner.calls, 2);
    assert!(sink.app_posts.borrow().is_empty());
    run("posting-session", &Forge::new(Ok(vec![])), &mut runner);
    assert_eq!(runner.calls, 2);
    let posts = sink.app_posts.borrow();
    assert_eq!(posts.len(), 2);
    assert!(posts.iter().all(|p| p["session"] == "producing-session"));
}

#[test]
fn a_settled_head_is_rechecked_when_forms_or_accounts_change() {
    let memory = std::sync::Mutex::default();
    let state = LaneState {
        memory: &memory,
        ledger: None,
        clock: &chrono::Utc::now,
    };
    let mut forge = Forge::new(Ok(vec![
        ee_review(10, "approve", HEAD, "APPROVED", "2026-12-28T10:00:00Z"),
        market_review(11, "competitive", HEAD, "APPROVED", "2026-12-28T10:01:00Z"),
    ]));
    forge.comments = vec![
        Comment::new("fleet", &body("ee", "approve", HEAD, BLOCK)),
        Comment::new("fleet", &body("market", "competitive", HEAD, BLOCK)),
    ];
    let sink = AppSink::default();
    let mut runner = ok_runner();
    let mut pass = |cfg: &Config| {
        run_lane_stats_with(
            cfg,
            None,
            "o/r",
            &forge,
            &Instr { fail_market: false },
            &sink,
            &mut runner,
            &state,
        )
    };
    pass(&comments_cfg());
    assert_eq!(forge.review_reads.get(), 0);
    let mut cfg = config(Some("reviews"));
    pass(&cfg);
    assert!(forge.review_reads.get() > 0);
    assert!(sink.app_posts.borrow().is_empty());
    cfg.apps.ee.as_mut().unwrap().account_id += 500;
    pass(&cfg);
    assert_eq!(sink.app_posts.borrow().len(), 1);
    assert_eq!(sink.app_posts.borrow()[0]["key"], "ee");
}

#[test]
fn the_production_app_sink_checks_write_scope_before_contacting_the_endpoint() {
    use crate::role_runner::ratification_app::PostError;
    use crate::role_runner::ratification_lane::GhCommentSink;
    let dir = tempfile::tempdir().unwrap();
    let head = "a".repeat(40);
    let apps = apps("reviews");
    let app = apps.app(Key::Ee).unwrap();
    for (repo, target) in [("o/r", "another/target"), ("malformed", "malformed")] {
        let sink = GhCommentSink {
            root: dir.path(),
            nwo: repo,
        };
        let post = ReviewPost::new(Key::Ee, "approve", target, 7, &head, None, "review");
        assert_eq!(sink.post_review(app, &post), Err(PostError::WriteScope));
    }
}

// ---- unreadable configuration, budgeted history --------------------------------

/// A tier that cannot be read may be the one naming the Apps: the lane posts
/// nothing under the tiers that remain, and readers get no policy.
#[test]
fn an_unreadable_override_tier_posts_nothing_and_leaves_the_policy_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir(root.join(".loom")).unwrap();
    std::fs::write(root.join(".loom/config.json"), doc(None).to_string()).unwrap();
    std::fs::create_dir(root.join(".loom-local")).unwrap();
    std::fs::write(root.join(crate::config_resolver::LOCAL_CONFIG_REL), "{").unwrap();
    let mut runner = ok_runner();
    let outcome = crate::role_runner::ratification_lane::tick_for_root(root, &mut runner);
    assert_eq!(outcome.reason, "config_unreadable");
    assert_eq!(outcome.selected, 0);
    assert!(crate::role_runner::ratification_policy::from_tiers(root).is_err());
}

/// A review walk the tick's read budget cannot start is unread, never empty.
#[test]
fn a_spent_read_budget_defers_the_review_history() {
    let temp = tempfile::tempdir().unwrap();
    let policy = crate::comment_trust::TrustPolicy::for_root(temp.path());
    let budget = Cell::new(0);
    let source =
        crate::role_runner::ratification_lane::GhPrSource::new(temp.path(), "o/r", &policy)
            .with_page_budget(&budget);
    let Err(why) = AppReviews::read(&apps("reviews"), &source, 7) else {
        panic!("deferred");
    };
    assert!(why.contains("read budget"), "{why}");
    assert_eq!(budget.get(), 0);
}
