//! Tests for the ratification gate (#15870): the marker the lane emits as
//! the central readers parse it, end to end through the report and the
//! gate, and the author/operator collision with its path to an independently
//! opened PR at the same commit.

use super::ratification_markers::{cfg, comments, ok_runner, Instr, Prs, Sink, HEAD};
use super::*;
use crate::champion_hold::ratification::Comment;
use crate::comment_trust::{Author, TrustPolicy};
use crate::forge_identity::FleetLogins;
use crate::role_runner::ratification_gate::{evaluate_gate, GateVerdict, WaitingOn};
use crate::role_runner::ratification_lane::{
    keys_marked, resolve_status, run_lane, Key, MarkerComment, MarkerFormat, MarkerLink,
};
use serde_json::json;

const BLOCK: &str = "o/r#7";
const AT: &str = "2026-11-28T12:00:00Z";

/// The central `2am/ratification` evaluator's marker regex, verbatim from
/// 2AMLogic/2am `infra/cloudflare/github-write/src/ratification.js` as read
/// at `a8d3715d` (the revision the issue reproduced the gate with).
const CENTRAL_EVALUATOR_MARKER: &str = r"<!--\s*RATIFY-KEY:\s*(ee|market)\s+verdict=(\S+)\s+block=\S+\s+sha=([0-9a-f]{40})\s+reviewer=\S+\s+date=\S+\s*-->";

/// `scripts/ratify-key.sh release`'s fixed-shape match (`release_main`, same
/// revision), translated from its bash `[[ =~ ]]`: the whole line, every
/// field present and single-spaced in the grammar's order.
const RELEASE_SCRIPT_MARKER: &str = r"^<!-- RATIFY-KEY: (ee|market) verdict=([^\s]+) block=([^\s]+) sha=([0-9a-f]{40}) reviewer=([^\s]+) date=([^\s]+) -->$";

fn lane_pass(runner: &mut dyn RoleInvocationRunner) -> Sink {
    let prs = Prs {
        author: "alice",
        listed: 0.into(),
    };
    let sink = Sink::default();
    run_lane(&cfg(), None, "o/r", &prs, &Instr { fail_market: false }, &sink, runner);
    sink
}

/// The posted bodies as the forge hands them back: trusted comments with
/// their identity, in posting order.
fn posted_as_comments(sink: &Sink) -> Vec<MarkerComment> {
    let at = chrono::DateTime::parse_from_rfc3339(AT)
        .unwrap()
        .with_timezone(&chrono::Utc);
    sink.posted
        .borrow()
        .iter()
        .enumerate()
        .map(|(i, (_, body))| MarkerComment {
            id: 100 + i as u64,
            created_at: at + chrono::TimeDelta::seconds(i as i64),
            url: format!("https://example/o/r/pull/7#issuecomment-{}", 100 + i as u64),
            body: body.clone(),
        })
        .collect()
}

fn mc(id: u64, body: &str) -> MarkerComment {
    MarkerComment {
        id,
        created_at: chrono::DateTime::parse_from_rfc3339(AT)
            .unwrap()
            .with_timezone(&chrono::Utc),
        url: format!("https://example/o/r/pull/7#issuecomment-{id}"),
        body: body.into(),
    }
}

/// A canonical marker as a hand-run key-apply posts it.
fn marker(key: &str, verdict: &str, sha: &str, block: &str) -> String {
    format!(
        "<!-- RATIFY-KEY: {key} verdict={verdict} block={block} sha={sha} reviewer=hand-run \
         date=2026-11-28T12:00:00Z -->\nreviewer=hand-run\n"
    )
}

/// The lane's retired first line.
fn legacy(key: &str, sha: &str) -> String {
    format!("<!-- ratify:key={key} sha={sha} -->\nreviewer=ratification-{key}\n")
}

fn policy() -> TrustPolicy {
    TrustPolicy::new(FleetLogins::single("fleet-bot"), None, Vec::new())
}

fn who(login: &str, association: &str) -> Author {
    Author::new(Some(login), Some(association))
}

/// A review row as the REST listing reports it.
fn review(id: u64, login: &str, association: &str, state: &str, commit: &str) -> serde_json::Value {
    json!({
        "id": id,
        "user": {"login": login, "type": "User"},
        "author_association": association,
        "state": state,
        "commit_id": commit,
        "html_url": format!("https://example/o/r/pull/7#pullrequestreview-{id}"),
        "submitted_at": AT,
    })
}

fn key(k: Key, verdict: Option<&str>) -> WaitingOn {
    WaitingOn::Key {
        key: k,
        verdict: verdict.map(str::to_string),
    }
}

const OP: WaitingOn = WaitingOn::OperatorApproval;

#[test]
fn the_posted_marker_line_is_the_one_both_central_readers_parse() {
    let sink = lane_pass(&mut ok_runner());
    let posted = sink.posted.borrow();
    assert_eq!(posted.len(), 2);
    let central = regex::Regex::new(CENTRAL_EVALUATOR_MARKER).unwrap();
    let release = regex::Regex::new(RELEASE_SCRIPT_MARKER).unwrap();
    let iso = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$").unwrap();
    for (i, (pr, body)) in posted.iter().enumerate() {
        assert_eq!(*pr, 7);
        // The central evaluator scans the whole body and takes the newest
        // match per key: exactly one, and it is the first line.
        let seen: Vec<(String, String, String)> = central
            .captures_iter(body)
            .map(|c| (c[1].to_string(), c[2].to_string(), c[3].to_string()))
            .collect();
        assert_eq!(seen.len(), 1, "{body}");
        let (k, verdict) = if i == 0 {
            ("ee", "approve")
        } else {
            ("market", "competitive")
        };
        assert_eq!(seen[0], (k.into(), verdict.into(), HEAD.into()));
        let line = body.lines().next().unwrap();
        assert!(line.starts_with("<!-- RATIFY-KEY: "), "{body}");
        // `release` matches the whole line and reads every field from it.
        let c = release
            .captures(line)
            .unwrap_or_else(|| panic!("release would not read: {line}"));
        assert_eq!(
            (&c[1], &c[2], &c[3], &c[4], &c[5]),
            (
                k,
                verdict,
                BLOCK,
                HEAD,
                if k == "ee" {
                    "ratification-ee"
                } else {
                    "ratification-market"
                }
            )
        );
        assert!(iso.is_match(&c[6]), "date={} is not ISO-8601 UTC", &c[6]);
        // The review follows the marker.
        assert!(body.contains("key review:"), "{body}");
    }
}

#[test]
fn the_posted_markers_drive_the_report_and_the_gate_end_to_end() {
    let sink = lane_pass(&mut ok_runner());
    let status = resolve_status(HEAD, "o/r", 7, &posted_as_comments(&sink));
    for (k, verdict, reviewer) in [
        (Key::Ee, "approve", "ratification-ee"),
        (Key::Market, "competitive", "ratification-market"),
    ] {
        let m = status.key(k).effective.as_ref().unwrap();
        assert_eq!(m.format, MarkerFormat::RatifyKey);
        assert_eq!((m.verdict.as_deref(), m.reviewer.as_deref()), (Some(verdict), Some(reviewer)));
    }
    let pr_author = who("loom-fleet-dispatch[bot]", "NONE");

    // Both keys in is two facts of three: the operator review is the third.
    let gate = evaluate_gate(&status, &pr_author, &[], &policy());
    assert_eq!(gate.verdict, GateVerdict::Hold(vec![OP]));
    assert_eq!((gate.operator.is_none(), gate.collision.is_none()), (true, true));

    // Not that third fact: a non-operator's approval, a mere comment, an
    // approval on another commit, or a review by a deleted account.
    for none in [
        review(1, "stranger", "NONE", "APPROVED", HEAD),
        review(2, "rjwalters", "OWNER", "COMMENTED", HEAD),
        review(3, "rjwalters", "OWNER", "PENDING", HEAD),
        review(4, "rjwalters", "OWNER", "APPROVED", &"f".repeat(40)),
        json!({"id": 5, "user": null, "state": "APPROVED", "commit_id": HEAD}),
        json!({"id": 6, "user": {"login": "fleet-bot[bot]", "type": "Bot"},
               "author_association": "OWNER", "state": "APPROVED", "commit_id": HEAD}),
    ] {
        let gate = evaluate_gate(&status, &pr_author, std::slice::from_ref(&none), &policy());
        assert_eq!(gate.verdict, GateVerdict::Hold(vec![OP]), "{none}");
    }

    // The operator's approving review, on this head.
    let approval = review(7, "rjwalters", "OWNER", "APPROVED", HEAD);
    let gate = evaluate_gate(&status, &pr_author, std::slice::from_ref(&approval), &policy());
    assert_eq!(gate.verdict, GateVerdict::Pass);
    assert_eq!(
        gate.operator
            .as_ref()
            .map(|a| (a.login.as_str(), a.review_id, a.url.as_deref())),
        Some(("rjwalters", Some(7), Some("https://example/o/r/pull/7#pullrequestreview-7")))
    );
    assert_eq!(gate.collision, None);

    // Their later CHANGES_REQUESTED is their standing review again: hold.
    let asked = review(8, "rjwalters", "OWNER", "CHANGES_REQUESTED", HEAD);
    let gate = evaluate_gate(&status, &pr_author, &[approval.clone(), asked.clone()], &policy());
    assert_eq!(gate.verdict, GateVerdict::Hold(vec![OP]));
    assert!(gate.operator.is_none());
    // A comment in between changes nothing either way.
    let noted = review(9, "rjwalters", "OWNER", "COMMENTED", HEAD);
    let again = review(10, "rjwalters", "OWNER", "APPROVED", HEAD);
    let gate = evaluate_gate(&status, &pr_author, &[asked, noted, again], &policy());
    assert_eq!(gate.verdict, GateVerdict::Pass);
    assert_eq!(gate.operator.unwrap().review_id, Some(10));
}

/// A session whose review is a negative verdict for each key.
struct Negative {
    last: Option<Key>,
}

impl RoleInvocationRunner for Negative {
    fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
        self.last = Some(if role == "ratification-market" {
            Key::Market
        } else {
            Key::Ee
        });
        RoleTickOutcome::Success
    }
    fn last_output(&self) -> Option<String> {
        Some(match self.last.unwrap_or(Key::Ee) {
            Key::Ee => {
                "## EE-key review: x\n\n**Overall verdict:** request-changes, the spec is unsafe.\n"
                    .into()
            }
            Key::Market => {
                "## Market-key review: x\n\n**Overall verdict:** escalate, no market data.\n".into()
            }
        })
    }
}

#[test]
fn a_negative_verdict_is_posted_in_the_marker_and_holds_the_gate() {
    let sink = lane_pass(&mut Negative { last: None });
    // The review was performed, so both keys are complete...
    assert_eq!(keys_marked(&comments(&sink), HEAD, BLOCK), vec![Key::Ee, Key::Market]);
    let status = resolve_status(HEAD, "o/r", 7, &posted_as_comments(&sink));
    assert_eq!(
        (
            status.ee.effective.as_ref().unwrap().verdict.clone(),
            status.market.effective.as_ref().unwrap().verdict.clone(),
        ),
        (Some("request-changes".into()), Some("escalate".into()))
    );
    // ...and neither approves, whatever an operator does.
    let pr_author = who("alice", "NONE");
    let approval = review(1, "rjwalters", "OWNER", "APPROVED", HEAD);
    let gate = evaluate_gate(&status, &pr_author, &[approval], &policy());
    assert_eq!(
        gate.verdict,
        GateVerdict::Hold(vec![
            key(Key::Ee, Some("request-changes")),
            key(Key::Market, Some("escalate")),
        ])
    );
    assert!(gate.operator.is_some(), "the approval is real; the keys are what hold");
}

#[test]
fn the_newest_verdict_is_the_gates_whatever_it_says() {
    let approve = marker("ee", "approve", HEAD, BLOCK);
    let refuse = marker("ee", "request-changes", HEAD, BLOCK);
    let market = marker("market", "competitive", HEAD, BLOCK);
    let (older, newer) = (mc(1, &approve), mc(2, &refuse));
    let pr_author = who("alice", "NONE");
    let approval = review(1, "rjwalters", "OWNER", "APPROVED", HEAD);
    // A re-review that withdrew approval supersedes it...
    let status = resolve_status(HEAD, "o/r", 7, &[older.clone(), newer.clone(), mc(3, &market)]);
    assert_eq!(
        evaluate_gate(&status, &pr_author, std::slice::from_ref(&approval), &policy()).verdict,
        GateVerdict::Hold(vec![key(Key::Ee, Some("request-changes"))])
    );
    // ...in the forge's creation order, not the listing's.
    let reversed = resolve_status(HEAD, "o/r", 7, &[mc(3, &market), newer, older]);
    assert_eq!(reversed, status);
    // ...and one that came around supersedes the refusal. The verdict read
    // here is the one the central evaluator's last-match-wins loop reads.
    let came_around = resolve_status(
        HEAD,
        "o/r",
        7,
        &[
            mc(1, &refuse),
            mc(2, &approve),
            mc(3, &marker("market", "competitive", HEAD, BLOCK)),
        ],
    );
    assert_eq!(
        evaluate_gate(&came_around, &pr_author, &[approval], &policy()).verdict,
        GateVerdict::Pass
    );
}

#[test]
fn prose_a_legacy_marker_or_another_prs_marker_never_releases_the_gate() {
    let pr_author = who("alice", "NONE");
    let approval = review(1, "rjwalters", "OWNER", "APPROVED", HEAD);
    let both_missing = || GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None), OP]);

    // Prose that says approve, from a trusted author, is not a marker.
    let prose = mc(
        1,
        "EE and market both approve this — ratifying.\n**Overall verdict:** approve\n",
    );
    let status = resolve_status(HEAD, "o/r", 7, &[prose]);
    // Even with a real operator approval beside it, prose completes no key.
    assert_eq!(
        evaluate_gate(&status, &pr_author, std::slice::from_ref(&approval), &policy()).verdict,
        GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None)])
    );

    // The marker is right but names another head, or another PR.
    for elsewhere in [
        marker("ee", "approve", &"f".repeat(40), BLOCK),
        marker("ee", "approve", HEAD, "o/r#8"),
        legacy("ee", &"f".repeat(40)),
    ] {
        let status = resolve_status(HEAD, "o/r", 7, &[mc(1, &elsewhere)]);
        assert_eq!(
            evaluate_gate(&status, &pr_author, &[], &policy()).verdict,
            both_missing(),
            "{elsewhere}"
        );
    }

    // A legacy marker was a review, so its key is not missing — but it says
    // nothing, so it never approves and an operator approval cannot carry it.
    let status = resolve_status(
        HEAD,
        "o/r",
        7,
        &[mc(1, &legacy("ee", HEAD)), mc(2, &legacy("market", HEAD))],
    );
    assert_eq!(
        keys_marked(&[Comment::new("fleet[bot]", &legacy("ee", HEAD))], HEAD, BLOCK),
        vec![Key::Ee]
    );
    assert_eq!(
        evaluate_gate(&status, &pr_author, std::slice::from_ref(&approval), &policy()).verdict,
        GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None)])
    );
    assert_eq!(status.ee.effective.unwrap().format, MarkerFormat::Legacy);
}

#[test]
fn an_operator_authored_pr_explains_its_hold_and_an_independent_companion_at_the_same_sha_passes_only_when_complete(
) {
    // The reported case (example-org/spec-repo#9): the sole operator's
    // account opened the PR, both keys are in at the head, and GitHub
    // refused the operator's approving review with HTTP 422.
    let sha = HEAD;
    let operator = who("rjwalters", "OWNER");
    let independent = who("loom-fleet-dispatch[bot]", "NONE");
    // Both trusted key results, on the thread of the PR each names.
    let keys_on = |pr: u64| {
        let block = format!("o/r#{pr}");
        vec![
            mc(1, &marker("ee", "approve", sha, &block)),
            mc(2, &marker("market", "competitive", sha, &block)),
        ]
    };
    // Even an approval recorded at the head by the author — which GitHub
    // would have refused — is not an independent one: the gate holds, and
    // says why rather than waiting in silence.
    let original = resolve_status(sha, "o/r", 9, &keys_on(9));
    let own = review(1, "rjwalters", "OWNER", "APPROVED", sha);
    let gate = evaluate_gate(&original, &operator, std::slice::from_ref(&own), &policy());
    assert_eq!(
        (gate.collision, gate.operator.as_ref().map(|a| a.login.clone())),
        (
            Some(crate::role_runner::ratification_gate::IdentityCollision {
                author: "rjwalters".into()
            }),
            None
        )
    );
    assert_eq!(gate.verdict, GateVerdict::Hold(vec![OP]));
    // Another operator may approve this head here; the collision is still
    // reported, since it is still true of the author.
    let other = review(2, "other-op", "MEMBER", "APPROVED", sha);
    let gate = evaluate_gate(&original, &operator, &[own.clone(), other], &policy());
    assert_eq!(gate.verdict, GateVerdict::Pass);
    assert!(gate.collision.is_some());

    // The companion: the same commit, opened by the fleet. Nothing recorded
    // on it yet — and the original's keys do not carry over, because a
    // marker is bound to its PR by block=.
    let foreign_keys = resolve_status(sha, "o/r", 10, &keys_on(9));
    assert_eq!(
        evaluate_gate(&foreign_keys, &independent, &[], &policy()).verdict,
        GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None), OP])
    );
    // Keys applied on the companion, no operator review yet.
    let companion = resolve_status(sha, "o/r", 10, &keys_on(10));
    let gate = evaluate_gate(&companion, &independent, &[], &policy());
    assert_eq!(
        (gate.verdict.clone(), gate.collision.is_none()),
        (GateVerdict::Hold(vec![OP]), true)
    );
    // An approval by a non-operator, or a comment by the operator, is not it.
    for none in [
        review(3, "stranger", "NONE", "APPROVED", sha),
        review(4, "rjwalters", "OWNER", "COMMENTED", sha),
    ] {
        assert_eq!(
            evaluate_gate(&companion, &independent, std::slice::from_ref(&none), &policy()).verdict,
            GateVerdict::Hold(vec![OP])
        );
    }
    // The operator's approving review on the companion's head: pass.
    let approval = review(5, "rjwalters", "OWNER", "APPROVED", sha);
    let gate = evaluate_gate(&companion, &independent, std::slice::from_ref(&approval), &policy());
    assert_eq!(gate.verdict, GateVerdict::Pass);
    assert_eq!(gate.operator.unwrap().login, "rjwalters");

    // A new commit invalidates it all: the keys name the old head, the
    // approval the old commit, and the gate holds on every fact again.
    let pushed = "f".repeat(40);
    let moved = resolve_status(&pushed, "o/r", 10, &keys_on(10));
    let gate = evaluate_gate(&moved, &independent, std::slice::from_ref(&approval), &policy());
    assert_eq!(
        gate.verdict,
        GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None), OP])
    );
    // Only once the keys are re-applied and the operator approves the new
    // head does it pass again.
    let block = "o/r#10";
    let redone = resolve_status(
        &pushed,
        "o/r",
        10,
        &[
            mc(6, &marker("ee", "approve", &pushed, block)),
            mc(7, &marker("market", "adequate-for-catalog", &pushed, block)),
        ],
    );
    let gate = evaluate_gate(
        &redone,
        &independent,
        &[
            approval,
            review(8, "rjwalters", "OWNER", "APPROVED", &pushed),
        ],
        &policy(),
    );
    assert_eq!(gate.verdict, GateVerdict::Pass);
}

#[test]
fn the_status_command_surfaces_the_collision_and_reads_only() {
    use crate::cli::ratification_lane_cmd::status_report;
    use crate::forge_identity::{Placement, RouteDecision};
    use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
    use crate::gh_invocation::{test_routing, test_support};

    let dir = tempfile::tempdir().unwrap();
    let reader = dir.path().join("reader");
    std::fs::create_dir(&reader).unwrap();
    let calls = dir.path().join("calls");
    let program = test_support::stub(
        dir.path(),
        "gh-gate",
        &format!(
            r#"printf '%s\n' "$*" >> '{calls}'
test "$1" = api || exit 64
case "$2" in
  repos/o/r/pulls/9) cat "${{0%/*}}/pr" ;;
  --include) case "$3" in
    *'/issues/9/comments?per_page=100&page=1') printf 'HTTP/2.0 200 OK\r\nEtag: W/"c9"\r\n\r\n'; cat "${{0%/*}}/comments" ;;
    *) exit 64 ;;
  esac ;;
  'repos/o/r/pulls/9/reviews?per_page=100') test "$3" = --paginate || exit 64; test ! -f "${{0%/*}}/revfail" || exit 1; cat "${{0%/*}}/reviews" ;;
  *) exit 64 ;;
esac"#,
            calls = calls.display(),
        ),
    );
    let _routing = test_routing::install_with_program(
        test_routing::TestRouting {
            decision: RouteDecision::Reader {
                dir: reader,
                app_id: "fixture-reader".into(),
                placement: Placement::Home,
            },
            env: DeriveEnv::default(),
            checkout: CwdAnswer::Unresolved,
        },
        program,
    );
    let root = dir.path();
    let run = || {
        std::fs::write(&calls, "").unwrap();
        status_report(root, "o/r", 9)
    };
    let record = |id: u64, login: &str, assoc: &str, body: &str| {
        json!({
            "id": id,
            "created_at": AT,
            "html_url": format!("https://example/o/r/pull/9#issuecomment-{id}"),
            "user": {"login": login, "type": "User"},
            "author_association": assoc,
            "body": body,
        })
    };
    let pr_record = |login: &str, kind: &str, assoc: &str, sha: &str| {
        std::fs::write(
            root.join("pr"),
            json!({
                "number": 9,
                "user": {"login": login, "type": kind},
                "author_association": assoc,
                "head": {"sha": sha},
                "base": {"sha": "0".repeat(40)},
            })
            .to_string(),
        )
        .unwrap();
    };
    let operator_review = json!([
        {"id": 11, "user": {"login": "rjwalters", "type": "User"}, "author_association": "OWNER",
         "state": "APPROVED", "commit_id": HEAD, "html_url": "https://example/o/r/pull/9#pullrequestreview-11"},
    ])
    .to_string();

    // The reported case: the operator's own PR. EE is in; market's only
    // marker is an untrusted lookalike; the operator left a prose "approve"
    // and — suppose the forge had let them — an approving review at the head.
    pr_record("rjwalters", "User", "OWNER", HEAD);
    std::fs::write(
        root.join("comments"),
        json!([
            record(1, "rjwalters", "OWNER", &marker("ee", "approve", HEAD, "o/r#9")),
            record(2, "stranger-7f3a", "NONE", &marker("market", "competitive", HEAD, "o/r#9")),
            record(3, "rjwalters", "OWNER", "I approve this — merge it."),
        ])
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("reviews"), &operator_review).unwrap();

    let out = run().unwrap();
    let seen = std::fs::read_to_string(&calls).unwrap();
    // Every call is a read, and the PR's own reads are exactly these three,
    // in order: no dispatch, no post. (The trust policy may also fetch the
    // fleet roster, `2AMLogic/.loom`, through the same `gh`; it is cached,
    // so whether it appears depends on what ran before.)
    let lines: Vec<&str> = seen.lines().collect();
    assert!(
        lines
            .iter()
            .all(|l| l.starts_with("api ") && !l.contains("-X")),
        "a non-read call: {seen}"
    );
    let own_reads: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| l.starts_with("api repos/o/r/") || l.starts_with("api --include repos/o/r/"))
        .collect();
    assert_eq!(
        own_reads,
        vec![
            "api repos/o/r/pulls/9",
            "api --include repos/o/r/issues/9/comments?per_page=100&page=1",
            "api repos/o/r/pulls/9/reviews?per_page=100 --paginate",
        ],
        "{seen}"
    );
    assert!(
        out.starts_with(&format!(
            "o/r#9\nReviewed head: {HEAD}\nPR author: @rjwalters\nee: effective {AT} \
             https://example/o/r/pull/9#issuecomment-1 (RATIFY-KEY) verdict=approve reviewer=hand-run\n"
        )),
        "{out}"
    );
    // The untrusted lookalike and the prose are not markers; the author's
    // own review is not an approval.
    assert!(
        out.contains("market: MISSING — no trusted market marker names this head\n"),
        "{out}"
    );
    assert!(!out.contains("issuecomment-2"), "{out}");
    assert!(!out.contains("issuecomment-3"), "{out}");
    assert!(!out.contains("pullrequestreview-11"), "{out}");
    assert!(
        out.contains(
            "Operator approval: none on this head — @rjwalters is this PR's author and an operator, \
             and GitHub rejects an approving review on your own pull request (HTTP 422), so that \
             account cannot record it here.\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("GATE: HOLD — waiting on: market key, operator approval.\n"),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "companion PR at the same commit {HEAD} from a non-operator identity"
        )),
        "{out}"
    );
    assert!(
        out.contains(
            "Name o/r#9 and {HEAD} in its body"
                .replace("{HEAD}", HEAD)
                .as_str()
        ),
        "{out}"
    );
    assert!(out.contains("Attempts on this host ("), "{out}");
    assert!(out.ends_with('\n'), "{out}");

    // An unreadable review history fails closed: an error, never a verdict
    // reached without reading it.
    std::fs::write(root.join("revfail"), "").unwrap();
    let err = run().unwrap_err().to_string();
    std::fs::remove_file(root.join("revfail")).unwrap();
    assert!(err.contains("reviews could not be read"), "{err}");
    std::fs::write(root.join("reviews"), json!([{"id": 1, "state": "APPROVED"}]).to_string())
        .unwrap();
    let err = run().unwrap_err().to_string();
    assert!(err.contains("malformed review record"), "{err}");
    std::fs::write(root.join("reviews"), &operator_review).unwrap();

    // The companion, read the same way: the fleet's PR, both keys in, the
    // operator's review at the head — PASS, and no collision.
    pr_record("loom-fleet-dispatch[bot]", "Bot", "NONE", HEAD);
    std::fs::write(
        root.join("comments"),
        json!([
            record(1, "rjwalters", "OWNER", &marker("ee", "approve", HEAD, "o/r#9")),
            record(2, "rjwalters", "OWNER", &marker("market", "competitive", HEAD, "o/r#9")),
        ])
        .to_string(),
    )
    .unwrap();
    let out = run().unwrap();
    assert!(out.contains("PR author: @loom-fleet-dispatch[bot]\n"), "{out}");
    assert!(
        out.contains("#issuecomment-2 (RATIFY-KEY) verdict=competitive reviewer=hand-run\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "Operator approval: @rjwalters APPROVED this head https://example/o/r/pull/9#pullrequestreview-11\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("GATE: PASS — both keys approve and @rjwalters approved this head.\n"),
        "{out}"
    );
    assert!(!out.contains("collision"), "{out}");

    // A pushed head: the same thread, nothing at the new head.
    let pushed = "f".repeat(40);
    pr_record("loom-fleet-dispatch[bot]", "Bot", "NONE", &pushed);
    let out = run().unwrap();
    assert!(out.contains(&format!("Reviewed head: {pushed}\n")), "{out}");
    assert!(out.contains("ee: MISSING"), "{out}");
    assert!(
        out.contains("GATE: HOLD — waiting on: ee key, market key, operator approval.\n"),
        "{out}"
    );
    assert!(
        !out.contains("pullrequestreview-11"),
        "a stale approval is not shown as one: {out}"
    );
}

#[test]
fn an_unknown_author_is_no_collision_and_a_legacy_link_shows_no_fields() {
    let status = resolve_status(HEAD, "o/r", 7, &[mc(1, &legacy("ee", HEAD))]);
    let gate = evaluate_gate(&status, &Author::new(None, None), &[], &policy());
    assert_eq!(gate.collision, None);
    assert_eq!(
        gate.verdict,
        GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None), OP])
    );
    let MarkerLink {
        verdict, reviewer, ..
    } = status.ee.effective.unwrap();
    assert_eq!((verdict, reviewer), (None, None));
}
