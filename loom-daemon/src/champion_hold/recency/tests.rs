use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use super::{evaluate, is_activity, State, LIMIT_HOURS, RECENCY_SENTINEL};

const NOW: &str = "2026-12-26T06:00:00Z";

fn now() -> DateTime<Utc> {
    NOW.parse().unwrap()
}

/// The moment `offset` from [`NOW`], as the forge writes it.
fn at(offset: Duration) -> String {
    (now() + offset).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn pull(created: &str) -> Value {
    // No more commits than any listing here holds, so none is cut short.
    json!({"created_at": created, "updated_at": NOW, "commits": 0})
}

fn commit(date: &str) -> Value {
    json!({"sha": "abc", "commit": {"committer": {"date": date}}})
}

fn comment(date: &str, body: &str) -> Value {
    json!({"created_at": date, "body": body})
}

fn stale(pull: &Value, commits: &[Value], trusted: &[Value]) -> bool {
    evaluate(pull, commits, trusted, now()).unwrap().state == State::Stale
}

#[test]
fn stale_is_strictly_more_than_twenty_four_hours() {
    let created = at(Duration::days(-3));
    assert_eq!(LIMIT_HOURS, 24);
    // The long file's shell truncates the age to whole hours and so fires
    // from 25 h; the criterion it states is "more than 24 h".
    for (offset, stale_expected) in [
        (Duration::hours(23), false),
        (Duration::hours(24), false),
        (Duration::hours(24) + Duration::seconds(1), true),
        (Duration::hours(24) + Duration::minutes(59), true),
        (Duration::hours(25), true),
    ] {
        let date = at(-offset);
        assert_eq!(
            stale(&pull(&created), &[commit(&date)], &[]),
            stale_expected,
            "last activity {offset} ago"
        );
    }
}

#[test]
fn a_commit_is_activity() {
    let created = at(Duration::days(-3));
    let pushed = at(Duration::hours(-2));
    let verdict =
        evaluate(&pull(&created), &[commit(&created), commit(&pushed)], &[], now()).unwrap();
    assert_eq!(verdict.state, State::Fresh);
    // As the forge wrote it, not reformatted: it keys the stale notice.
    assert_eq!(verdict.last, pushed);
    assert_eq!(verdict.age, Duration::hours(2));
    // The oldest commit does not count when a newer one does.
    assert!(stale(
        &pull(&created),
        &[commit(&at(Duration::hours(-30))), commit(&created)],
        &[]
    ));
}

#[test]
fn a_trusted_comment_that_is_not_champions_own_is_activity() {
    let created = at(Duration::days(-3));
    let asked = at(Duration::hours(-1));
    let verdict = evaluate(
        &pull(&created),
        &[],
        &[comment(
            &asked,
            "Rebased onto main, please take another look",
        )],
        now(),
    )
    .unwrap();
    assert_eq!((verdict.state, verdict.last.clone()), (State::Fresh, asked));
    // Older than the newest commit: the commit is the last activity.
    assert_eq!(
        evaluate(
            &pull(&created),
            &[commit(&at(Duration::hours(-3)))],
            &[comment(&at(Duration::hours(-4)), "earlier")],
            now()
        )
        .unwrap()
        .last,
        at(Duration::hours(-3))
    );
}

#[test]
fn champions_own_output_and_lease_records_are_not_activity() {
    let created = at(Duration::days(-3));
    let tick = at(Duration::minutes(-10));
    for body in [
        "<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head=abc -->",
        "<!-- champion:stale-pr-notice:2026-12-23T06:00:00Z -->",
        "**Champion: Merge Failed**\n\n---\n*Automated by Champion role*",
        "<!-- loom:pr-lease-released role=judge host=h sweep=s step=judge -->",
    ] {
        assert!(!is_activity(body), "{body}");
        assert!(
            stale(&pull(&created), &[], &[comment(&tick, body)]),
            "a tick's own write must not reset the clock: {body}"
        );
    }
    assert!(is_activity("lgtm, ship it"));
    // A person naming a lease record in a sentence is not one: only the
    // record's comment frame is bookkeeping.
    assert!(is_activity(
        "the loom:pr-lease record above is wrong, I am looking at this today"
    ));
}

#[test]
fn the_creation_time_is_the_floor() {
    let created = at(Duration::hours(-25));
    assert!(stale(&pull(&created), &[], &[]));
    let verdict = evaluate(&pull(&created), &[], &[], now()).unwrap();
    assert_eq!(verdict.last, created);
    assert!(!stale(&pull(&at(Duration::hours(-24))), &[], &[]));
}

#[test]
fn updated_at_is_never_read() {
    // #6843: GitHub bumps it on any write, Champion's own included.
    let mut pull = pull(&at(Duration::days(-3)));
    for updated in [at(Duration::days(-3)), at(Duration::seconds(-1))] {
        pull["updated_at"] = json!(updated);
        assert!(stale(&pull, &[], &[]), "updated_at {updated}");
    }
}

#[test]
fn a_commit_dated_ahead_of_the_clock_is_not_stale() {
    let created = at(Duration::days(-3));
    assert!(!stale(&pull(&created), &[commit(&at(Duration::minutes(5)))], &[]));
}

#[test]
fn an_input_that_cannot_be_dated_is_an_error_not_a_verdict() {
    let created = at(Duration::hours(-1));
    assert_eq!(evaluate(&json!({}), &[], &[], now()), Err("created_at"));
    assert_eq!(
        evaluate(&json!({"created_at": "yesterday"}), &[], &[], now()),
        Err("created_at")
    );
    assert_eq!(evaluate(&json!({"created_at": ""}), &[], &[], now()), Err("created_at"));
    // The commit that cannot be dated may be the latest activity.
    assert_eq!(
        evaluate(&pull(&created), &[json!({"sha": "abc"})], &[], now()),
        Err("commit date")
    );
    assert_eq!(
        evaluate(&pull(&created), &[commit(&created), commit("2026-12-25 22:36:30")], &[], now()),
        Err("commit date")
    );
    // So may the comment, when it would have counted.
    assert_eq!(
        evaluate(&pull(&created), &[], &[json!({"body": "still here?"})], now()),
        Err("comment date")
    );
    assert_eq!(
        evaluate(&pull(&created), &[], &[comment("not a date", "still here?")], now()),
        Err("comment date")
    );
    // What would not have counted needs no date.
    assert_eq!(
        evaluate(&pull(&created), &[], &[json!({"body": "champion: x"})], now())
            .unwrap()
            .state,
        State::Fresh
    );
    // A record without a body cannot be classified, so it may be activity.
    assert_eq!(
        evaluate(&pull(&created), &[], &[json!({"created_at": created})], now()),
        Err("comment body")
    );
    // The GraphQL spelling of the field reads the same.
    let asked = at(Duration::minutes(-30));
    let verdict = evaluate(
        &pull(&at(Duration::hours(-2))),
        &[],
        &[json!({"createdAt": asked, "body": "ping"})],
        now(),
    )
    .unwrap();
    assert_eq!((verdict.state, verdict.last.as_str()), (State::Fresh, asked.as_str()));
}

#[test]
fn the_line_names_state_pr_last_and_age() {
    let created = "2026-12-24T05:00:00Z";
    let verdict = evaluate(&pull(created), &[], &[], now()).unwrap();
    assert_eq!(verdict.state, State::Stale);
    assert_eq!(
        verdict.line(7),
        format!("{RECENCY_SENTINEL} state=stale pr=7 last=2026-12-24T05:00:00Z age=176400")
    );
    let fresh = evaluate(&pull(&at(Duration::hours(-1))), &[], &[], now()).unwrap();
    assert_eq!(
        fresh.line(17869),
        format!(
            "{RECENCY_SENTINEL} state=fresh pr=17869 last={} age=3600",
            at(Duration::hours(-1))
        )
    );
    assert_eq!(State::Fresh.as_str(), "fresh");
}

/// The long file: the other statement of the criterion.
const LONG_FILE: &str =
    include_str!("../../../../defaults/.claude/commands/loom/champion-pr-merge.md");

/// The short contract the default `auto` profile runs Champion on.
const CONTRACT: &str = include_str!("../../../../defaults/roles/minimal/champion.md");

#[test]
fn a_date_in_the_future_is_no_verdict() {
    let created = at(Duration::days(-3));
    let skewed = at(Duration::minutes(5));
    assert!(!stale(&pull(&created), &[commit(&skewed)], &[]));
    let ahead = at(Duration::minutes(5) + Duration::seconds(1));
    for (commits, trusted) in [
        (vec![commit(&ahead)], vec![]),
        (vec![], vec![comment(&ahead, "hello")]),
    ] {
        assert_eq!(
            evaluate(&pull(&created), &commits, &trusted, now()),
            Err("activity date (in the future)")
        );
    }
}

#[test]
fn a_cut_short_commit_listing_never_proves_stale() {
    let created = at(Duration::days(-3));
    let listed = [commit(&created)];
    let mut longer = pull(&created);
    longer["commits"] = json!(2);
    let uncounted = json!({"created_at": created});
    for short in [&longer, &uncounted] {
        assert_eq!(evaluate(short, &listed, &[], now()), Err("commits (listing incomplete)"));
    }
    // What was listed is real activity, so it still proves fresh.
    let recent = [commit(&at(Duration::hours(-1)))];
    assert!(!stale(&longer, &recent, &[]));
}

/// The long file's recency window and its bookkeeping exclusion, so the two
/// statements of the rule cannot drift apart unnoticed.
#[test]
fn the_long_file_states_the_same_window_and_exclusions() {
    for text in [
        "RECENCY_LIMIT=24",
        "test(\"champion:|Automated by Champion role|loom:pr-lease\")",
        "<!-- champion:stale-pr-notice:$LAST_ACTIVITY -->",
        "<!-- champion:held-stale-suspended -->",
        // The steps the short contract points here for.
        "<!-- champion:merge-risk-hold -->",
        "#### Sticky holds",
        "**Hold behavior**",
    ] {
        assert!(LONG_FILE.contains(text), "champion-pr-merge.md no longer says `{text}`");
    }
    let body = "<!-- loom:lease host=h -->\n*Automated by Champion role*";
    assert!(!is_activity(body), "what its exclusion test excludes, this excludes");
}

/// The contract carries both criteria (#17869). Merge-risk is a judgement no
/// check can make, so the contract states it; recency is decided by this verb,
/// which the contract must still require before the merge. The hold, release
/// and stale steps are the long file's, which the contract must point at.
#[test]
fn the_short_contract_states_merge_risk_and_gates_the_merge_on_recency() {
    for text in [
        "diff composition",
        "blast radius",
        "Judge review depth",
        "revertability",
        "hold on any red or unsure merge-risk axis",
        "never size alone",
        "Holds are sticky",
        "`loom:auto-merge-ok` waives merge-risk alone",
        "`fresh` from `loom-daemon champion-hold recency --pr <PR>`",
        "Even if held",
        "Hold, release and `stale` steps: `.claude/commands/loom/champion-pr-merge.md` (Loom source: under `defaults/`)",
    ] {
        assert!(
            CONTRACT.contains(text),
            "defaults/roles/minimal/champion.md no longer says `{text}`; an `auto` Champion \
             would merge without it"
        );
    }
    let at = |text: &str| CONTRACT.find(text).expect(text);
    let classify = at("champion-hold classify --pr <PR>");
    let recency = at("champion-hold recency --pr <PR>");
    let ratification = at("champion-hold ratification --pr <PR>");
    let offer = at("merge-pr batch-publish --passed <PR>@<EVALUATED_SHA>");
    let merge = at("merge-pr.sh <PR> --expected-head");
    assert!(
        classify < recency && recency < ratification && ratification < offer && offer < merge,
        "only offer a head after the Champion gates and before individual merge"
    );
}
