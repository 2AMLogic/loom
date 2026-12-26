//! Tests for the ratification gate (#15870, #16711): the marker the lane
//! emits as the central readers parse it, end to end through the report and
//! the gate. Two approving keys at the current head pass with no operator
//! sign-off (#16708); a missing, negative, untrusted or stale key holds.

use super::ratification_markers::{cfg, comments, ok_runner, Instr, Prs, Sink, HEAD};
use super::*;
use crate::champion_hold::ratification::Comment;
use crate::role_runner::ratification_gate::{evaluate_gate, GateVerdict, WaitingOn};
use crate::role_runner::ratification_lane::{
    keys_marked, resolve_status, run_lane, EeClassification, Key, MarkerComment, MarkerFormat,
    MarkerLink,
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
            author: "loom[bot]".into(),
            body: body.clone(),
            operator: false,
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
        author: "loom[bot]".into(),
        body: body.into(),
        operator: false,
    }
}

/// A canonical marker as a hand-run key-apply posts it.
fn marker(key: &str, verdict: &str, sha: &str, block: &str) -> String {
    let mut body = format!(
        "<!-- RATIFY-KEY: {key} verdict={verdict} block={block} sha={sha} reviewer=hand-run \
         date=2026-11-28T12:00:00Z -->\nreviewer=hand-run\n"
    );
    // A market `not-applicable` is evidence only with its row list.
    if (key, verdict) == ("market", "not-applicable") {
        body.push_str("\nVerdict:\n\nOut-of-scope rows\n\n|Row|Why|\n|-|-|\n|note|internal|\n");
    }
    body
}

/// The lane's retired first line.
fn legacy(key: &str, sha: &str) -> String {
    format!("<!-- ratify:key={key} sha={sha} -->\nreviewer=ratification-{key}\n")
}

fn key(k: Key, verdict: Option<&str>) -> WaitingOn {
    WaitingOn::Key {
        key: k,
        verdict: verdict.map(str::to_string),
    }
}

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

    // #16711: both keys approving this head is the whole gate — no operator
    // review is read or needed.
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);
    assert!(evaluate_gate(&status).passes());

    // A push makes both keys stale: the same markers at another head hold.
    let moved = resolve_status(&"f".repeat(40), "o/r", 7, &posted_as_comments(&sink));
    assert_eq!(
        evaluate_gate(&moved),
        GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None)])
    );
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
    // ...and neither approves, so the gate holds on both.
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![
            key(Key::Ee, Some("request-changes")),
            key(Key::Market, Some("escalate")),
        ])
    );
}

#[test]
fn the_newest_verdict_is_the_gates_whatever_it_says() {
    let approve = marker("ee", "approve", HEAD, BLOCK);
    let refuse = marker("ee", "request-changes", HEAD, BLOCK);
    let market = marker("market", "competitive", HEAD, BLOCK);
    let (older, newer) = (mc(1, &approve), mc(2, &refuse));
    // A re-review that withdrew approval supersedes it...
    let status = resolve_status(HEAD, "o/r", 7, &[older.clone(), newer.clone(), mc(3, &market)]);
    assert_eq!(
        evaluate_gate(&status),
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
    assert_eq!(evaluate_gate(&came_around), GateVerdict::Pass);
}

#[test]
fn prose_a_legacy_marker_or_another_prs_marker_never_releases_the_gate() {
    let both_missing = || GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None)]);

    // Prose that says approve, from a trusted author, is not a marker.
    let prose = mc(
        1,
        "EE and market both approve this — ratifying.\n**Overall verdict:** approve\n",
    );
    let status = resolve_status(HEAD, "o/r", 7, &[prose]);
    assert_eq!(evaluate_gate(&status), both_missing());

    // The marker is right but names another head, or another PR.
    for elsewhere in [
        marker("ee", "approve", &"f".repeat(40), BLOCK),
        marker("ee", "approve", HEAD, "o/r#8"),
        legacy("ee", &"f".repeat(40)),
    ] {
        let status = resolve_status(HEAD, "o/r", 7, &[mc(1, &elsewhere)]);
        assert_eq!(evaluate_gate(&status), both_missing(), "{elsewhere}");
    }

    // A legacy marker was a review, so its key is not missing — but it says
    // nothing, so it never approves.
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
    assert_eq!(evaluate_gate(&status), both_missing());
    assert_eq!(status.ee.effective.unwrap().format, MarkerFormat::Legacy);
}

#[test]
fn the_status_command_passes_on_two_keys_holds_on_one_and_reads_only() {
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
  --include) case "$3" in
    repos/o/r/pulls/9) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat "${{0%/*}}/pr"; exit 0 ;;
    *'/issues/9/comments?per_page=100&page=1') printf 'HTTP/2.0 200 OK\r\nEtag: W/"c9"\r\n\r\n'; cat "${{0%/*}}/comments" ;;
    *) exit 64 ;;
  esac ;;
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
    crate::test_git_helpers::run(root, &["init", "-q"]);
    crate::test_git_helpers::run(root, &["remote", "add", "origin", "https://github.com/o/r.git"]);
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
    // The operator's own PR: EE is in; market's only marker is an untrusted
    // lookalike; the operator left a prose "approve". No operator review is
    // read at all (#16711).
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

    let out = run().unwrap();
    let seen = std::fs::read_to_string(&calls).unwrap();
    // Every call is a read, and the PR's own reads are exactly these two,
    // in order: no review read, no dispatch, no post. (The trust policy may
    // also fetch the fleet roster, `2AMLogic/.loom`, through the same `gh`;
    // it is cached, so whether it appears depends on what ran before.)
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
            "api --include repos/o/r/pulls/9",
            "api --include repos/o/r/issues/9/comments?per_page=100&page=1",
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
    // The untrusted lookalike and the prose are not markers.
    assert!(
        out.contains("market: MISSING — no trusted market marker names this head\n"),
        "{out}"
    );
    assert!(!out.contains("issuecomment-2"), "{out}");
    assert!(!out.contains("issuecomment-3"), "{out}");
    assert!(out.contains("GATE: HOLD — waiting on: market key.\n"), "{out}");
    assert!(!out.contains("Operator approval"), "{out}");
    assert!(out.contains("Attempts on this host ("), "{out}");
    assert!(out.ends_with('\n'), "{out}");

    // Both trusted keys at the head: PASS, whoever authored the PR, with
    // no operator review on record — and the veto named instead.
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
    assert!(
        out.contains("#issuecomment-2 (RATIFY-KEY) verdict=competitive reviewer=hand-run\n"),
        "{out}"
    );
    assert!(
        out.contains("GATE: PASS — both keys approve this head. No operator sign-off is needed"),
        "{out}"
    );
    assert!(out.contains("veto within 24 hours of the merge"), "{out}");

    // #17857: a market `not-applicable` beside the ee approve passes the same
    // way, its verdict shown on its row...
    std::fs::write(
        root.join("comments"),
        json!([
            record(1, "rjwalters", "OWNER", &marker("ee", "approve", HEAD, "o/r#9")),
            record(2, "rjwalters", "OWNER", &marker("market", "not-applicable", HEAD, "o/r#9")),
        ])
        .to_string(),
    )
    .unwrap();
    let out = run().unwrap();
    assert!(
        out.contains("#issuecomment-2 (RATIFY-KEY) verdict=not-applicable reviewer=hand-run\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "GATE: PASS — the ee key approves this head and the market key found nothing to \
             score (not-applicable). No operator sign-off is needed"
        ),
        "{out}"
    );
    assert!(!out.contains("GATE: PASS — both keys approve"), "{out}");
    // ...and holds, saying why, once the ee review says relax-after-fail.
    std::fs::write(
        root.join("comments"),
        json!([
            record(
                1,
                "rjwalters",
                "OWNER",
                &format!(
                    "{}Change type (Step 1): relax-after-fail\n",
                    marker("ee", "approve", HEAD, "o/r#9")
                )
            ),
            record(2, "rjwalters", "OWNER", &marker("market", "not-applicable", HEAD, "o/r#9")),
        ])
        .to_string(),
    )
    .unwrap();
    let out = run().unwrap();
    assert!(
        out.contains(
            "GATE: HOLD — waiting on: market key (verdict not-applicable never clears an ee review \
             that says relax-after-fail: only a scored verdict can).\n"
        ),
        "{out}"
    );

    // A pushed head: the same thread, nothing at the new head.
    let pushed = "f".repeat(40);
    pr_record("loom-fleet-dispatch[bot]", "Bot", "NONE", &pushed);
    let out = run().unwrap();
    assert!(out.contains(&format!("Reviewed head: {pushed}\n")), "{out}");
    assert!(out.contains("ee: MISSING"), "{out}");
    assert!(out.contains("GATE: HOLD — waiting on: ee key, market key.\n"), "{out}");
}

#[test]
fn a_legacy_link_shows_no_fields_and_holds() {
    let status = resolve_status(HEAD, "o/r", 7, &[mc(1, &legacy("ee", HEAD))]);
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![key(Key::Ee, None), key(Key::Market, None)])
    );
    let MarkerLink {
        verdict, reviewer, ..
    } = status.ee.effective.unwrap();
    assert_eq!((verdict, reviewer), (None, None));
}

/// #17857: the market key's `not-applicable` clears only beside an ee
/// `approve` at the same head, and never beside an ee review that classifies
/// its own case `relax-after-fail`.
#[test]
fn a_market_not_applicable_clears_only_beside_an_approving_ee_key() {
    let na = marker("market", "not-applicable", HEAD, BLOCK);
    let named = |ee: Option<&str>| {
        let mut comments = vec![mc(1, &na)];
        comments.extend(ee.map(|body| mc(2, body)));
        evaluate_gate(&resolve_status(HEAD, "o/r", 7, &comments))
    };
    // The ee key missing, at an older head, or requesting changes: the market
    // word stands on nothing, and the gate names both keys.
    let waiting = |verdict: Option<&str>| {
        vec![
            key(Key::Ee, verdict),
            key(Key::Market, Some("not-applicable")),
        ]
    };
    assert_eq!(named(None), GateVerdict::Hold(waiting(None)));
    assert_eq!(
        named(Some(&marker("ee", "request-changes", HEAD, BLOCK))),
        GateVerdict::Hold(waiting(Some("request-changes")))
    );
    assert_eq!(
        named(Some(&marker("ee", "approve", &"f".repeat(40), BLOCK))),
        GateVerdict::Hold(waiting(None))
    );
    assert_eq!(named(Some(&legacy("ee", HEAD))), GateVerdict::Hold(waiting(None)));
    // An ee marker carrying the market word is no ee approval either.
    assert_eq!(
        named(Some(&marker("ee", "not-applicable", HEAD, BLOCK))),
        GateVerdict::Hold(waiting(Some("not-applicable")))
    );
    // Beside this head's ee approve the gate passes: no operator sign-off.
    let approve = marker("ee", "approve", HEAD, BLOCK);
    assert_eq!(named(Some(&approve)), GateVerdict::Pass);
    // ...but not when the ee review says relax-after-fail, wherever and in
    // whatever case its comment says it.
    for said in [
        format!("{approve}Change type (Step 1): Relax-After-Fail\n"),
        format!("change type: relax-after-fail.\n{approve}"),
    ] {
        let status = resolve_status(HEAD, "o/r", 7, &[mc(1, &na), mc(2, &said)]);
        assert_eq!(
            status.ee.effective.as_ref().unwrap().ee_classification,
            EeClassification::RelaxAfterFail,
            "{said}"
        );
        assert_eq!(evaluate_gate(&status), GateVerdict::Hold(vec![WaitingOn::RelaxAfterFail]));
    }
    // The near-miss of a market review's own heading is not the word.
    let said = format!("{na}### Relax-after-measured-FAIL check\nnot applicable here.\n");
    let status = resolve_status(HEAD, "o/r", 7, &[mc(1, &said), mc(2, &approve)]);
    assert_eq!(
        status.market.effective.as_ref().unwrap().ee_classification,
        EeClassification::Unflagged
    );
    assert_eq!(
        status.ee.effective.as_ref().unwrap().ee_classification,
        EeClassification::Unflagged
    );
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);
    // A newer ee review that does not say it is the effective one.
    let status = resolve_status(
        HEAD,
        "o/r",
        7,
        &[
            mc(1, &format!("{approve}Change type (Step 1): relax-after-fail\n")),
            mc(2, &na),
            mc(3, &approve),
        ],
    );
    assert_eq!(evaluate_gate(&status), GateVerdict::Pass);
}

#[test]
fn multipart_ee_reviews_carry_the_full_classification_into_the_gate() {
    use super::ratification_markers::{post_ee_review, valid_review};
    use crate::role_runner::ratification_lane::MAX_VERDICT_CHARS;
    let market = mc(1, &marker("market", "not-applicable", HEAD, BLOCK));
    // Include a classification entirely in part two and one split across the boundary.
    let boundary = MAX_VERDICT_CHARS - valid_review(Key::Ee).len() - 1;
    for (pad, tail, expected) in [
        (
            boundary + 100,
            "Relax-After-Fail",
            GateVerdict::Hold(vec![WaitingOn::RelaxAfterFail]),
        ),
        (
            boundary - 4,
            "Relax-After-Fail",
            GateVerdict::Hold(vec![WaitingOn::RelaxAfterFail]),
        ),
        (boundary + 100, "ordinary change", GateVerdict::Pass),
    ] {
        let sink = Sink::default();
        let posted = post_ee_review(&sink, &format!("{}{tail}", "x".repeat(pad)));
        assert_eq!(
            posted[0].1,
            vec![(Key::Ee, crate::role_runner::ratification_lane::KeyPost::Posted)]
        );
        let mut comments = posted_as_comments(&sink);
        assert_eq!(comments.len(), 2);
        comments.push(market.clone());
        assert_eq!(evaluate_gate(&resolve_status(HEAD, "o/r", 7, &comments)), expected);
    }
}

#[test]
fn a_truncated_ee_approval_needs_fresh_evidence_for_not_applicable() {
    use crate::role_runner::ratification_lane::MAX_VERDICT_CHARS;
    let ee = format!(
        "{}\nVerdict:\n\n{}\n[truncated: last 42 characters omitted]\n",
        marker("ee", "approve", HEAD, BLOCK),
        "x".repeat(MAX_VERDICT_CHARS)
    );
    let mut comments = vec![
        mc(1, &ee),
        mc(2, &marker("market", "not-applicable", HEAD, BLOCK)),
    ];
    let status = resolve_status(HEAD, "o/r", 7, &comments);
    assert_eq!(
        evaluate_gate(&status),
        GateVerdict::Hold(vec![WaitingOn::UnknownEeClassification])
    );

    comments.push(mc(3, &marker("ee", "approve", HEAD, BLOCK)));
    assert_eq!(evaluate_gate(&resolve_status(HEAD, "o/r", 7, &comments)), GateVerdict::Pass);
}

#[test]
fn editing_an_ee_continuation_invalidates_the_posted_classification() {
    use super::ratification_markers::post_ee_review;
    use crate::champion_hold::ratification::review_stamp;
    use crate::role_runner::ratification_lane::MAX_VERDICT_CHARS;
    let sink = Sink::default();
    post_ee_review(
        &sink,
        &format!("{}\nChange type: administrative", "x".repeat(MAX_VERDICT_CHARS)),
    );
    let mut comments = posted_as_comments(&sink);
    assert_eq!(comments.len(), 2);
    for comment in &mut comments {
        comment.body = crate::forge_comment::append_dashboard_footer("o/r", 7, true, &comment.body);
    }
    comments.push(mc(1, &marker("market", "not-applicable", HEAD, BLOCK)));
    let before = resolve_status(HEAD, "o/r", 7, &comments);
    assert_eq!(evaluate_gate(&before), GateVerdict::Pass);

    let mut missing = comments.clone();
    missing.remove(0);
    assert_eq!(
        evaluate_gate(&resolve_status(HEAD, "o/r", 7, &missing)),
        GateVerdict::Hold(vec![WaitingOn::UnknownEeClassification])
    );
    comments[0].body = comments[0]
        .body
        .replace("administrative", "relax-after-fail");
    let after = resolve_status(HEAD, "o/r", 7, &comments);
    assert_eq!(
        evaluate_gate(&after),
        GateVerdict::Hold(vec![WaitingOn::UnknownEeClassification])
    );
    assert_ne!(review_stamp(Some(&before)), review_stamp(Some(&after)));
}

#[test]
fn multipart_evidence_is_bound_to_the_review_and_its_author() {
    use super::ratification_markers::post_ee_review;
    use crate::role_runner::ratification_lane::MAX_VERDICT_CHARS;
    let post = |tail: &str| {
        let sink = Sink::default();
        post_ee_review(&sink, &format!("{}\n{tail}", "x".repeat(MAX_VERDICT_CHARS * 2)));
        posted_as_comments(&sink)
    };
    let mut comments = post("administrative");
    assert_eq!(comments.len(), 3);
    // A failed earlier attempt left both continuations at this head.
    let mut retry = post("other review");
    retry.pop();
    for part in &mut retry {
        part.id -= 10;
    }
    comments.extend(retry);
    comments.push(mc(1, &marker("market", "not-applicable", HEAD, BLOCK)));
    let gate = |history: &[MarkerComment]| evaluate_gate(&resolve_status(HEAD, "o/r", 7, history));
    assert_eq!(gate(&comments), GateVerdict::Pass);
    comments.reverse();
    assert_eq!(gate(&comments), GateVerdict::Pass);
    let part = comments.iter_mut().find(|c| c.id == 100).unwrap();
    part.author = "another-trusted-author".into();
    assert_eq!(gate(&comments), GateVerdict::Hold(vec![WaitingOn::UnknownEeClassification]));
}

#[test]
fn older_multipart_ee_reviews_cannot_clear_an_unknown_classification() {
    let market = mc(1, &marker("market", "not-applicable", HEAD, BLOCK));
    let ee = format!(
        "{}Reviewed head: {HEAD}\nReview part 1/2; parts 2..2 follow as separate comments.\n\nVerdict:\n\n",
        marker("ee", "approve", HEAD, BLOCK)
    );
    // An apparent all-clear printed in review prose cannot attest to the missing part.
    let unknown =
        mc(2, &format!("{ee}EE full-review classification: no measured failure relaxed\n"));
    let gate = |body| evaluate_gate(&resolve_status(HEAD, "o/r", 7, &[market.clone(), body]));
    assert_eq!(gate(unknown), GateVerdict::Hold(vec![WaitingOn::UnknownEeClassification]));
    // The first classification format had an all-clear but no digest.
    let unbound = ee.replace(
        "\n\nVerdict:",
        "\nEE full-review classification: no measured failure relaxed\n\nVerdict:",
    );
    assert_eq!(
        gate(mc(2, &unbound)),
        GateVerdict::Hold(vec![WaitingOn::UnknownEeClassification])
    );
    assert_eq!(
        gate(mc(2, &format!("{ee}Relax-After-Fail"))),
        GateVerdict::Hold(vec![WaitingOn::RelaxAfterFail])
    );
}

/// The gate releases on the row list as the comments stand, not on the token:
/// with the continuation that carries the table gone or edited, it holds.
#[test]
fn a_multipart_not_applicable_holds_once_its_row_list_is_gone() {
    use super::ratification_markers::post_market_review;
    use crate::champion_hold::ratification::review_stamp;
    use crate::role_runner::ratification_lane::MAX_VERDICT_CHARS;
    let sink = Sink::default();
    post_market_review(
        &sink,
        &format!(
            "{}\n\nOut-of-scope rows\n\n|Row|Why|\n|-|-|\n|note|internal|\n",
            "x".repeat(MAX_VERDICT_CHARS - 10)
        ),
    );
    let mut comments = posted_as_comments(&sink);
    assert_eq!(comments.len(), 2);
    comments.push(mc(1, &marker("ee", "approve", HEAD, BLOCK)));
    let status = |history: &[MarkerComment]| resolve_status(HEAD, "o/r", 7, history);
    let held = GateVerdict::Hold(vec![WaitingOn::MissingRowList]);
    let before = status(&comments);
    assert_eq!(evaluate_gate(&before), GateVerdict::Pass);

    // A web edit can re-encode either comment independently. The same
    // continuation must still verify, and a changed reason must still hold.
    for part in 0..2 {
        let mut saved = comments.clone();
        saved[part].body =
            crate::forge_comment::append_dashboard_footer("o/r", 7, true, &saved[part].body)
                .replace('\n', "\r\n");
        assert_eq!(evaluate_gate(&status(&saved)), GateVerdict::Pass, "part {part}");
        saved[0].body = saved[0].body.replace("internal", "visible");
        assert_eq!(evaluate_gate(&status(&saved)), held, "part {part}");
    }

    let mut edited = comments.clone();
    edited[0].body = edited[0].body.replace("internal", "visible");
    assert_eq!(evaluate_gate(&status(&edited)), held);
    comments.remove(0);
    let after = status(&comments);
    assert_eq!(evaluate_gate(&after), held);
    assert_ne!(review_stamp(Some(&before)), review_stamp(Some(&after)));
}

#[test]
fn a_single_comment_not_applicable_survives_a_crlf_save() {
    use super::ratification_markers::post_market_review;

    let sink = Sink::default();
    post_market_review(
        &sink,
        "Out-of-scope rows\n\n| Row | Why |\n| --- | --- |\n| Build note | Internal only |",
    );
    let mut posted = posted_as_comments(&sink);
    assert_eq!(posted.len(), 1);
    let market = posted.pop().unwrap();
    let ee = marker("ee", "approve", HEAD, BLOCK);
    let body = crate::forge_comment::append_dashboard_footer("o/r", 7, true, &market.body);
    for body in [body.clone(), body.replace('\n', "\r\n")] {
        assert_eq!(
            keys_marked(&[Comment::new(&market.author, &body)], HEAD, BLOCK),
            vec![Key::Market]
        );
        let mut comments = [mc(1, &ee), mc(market.id, &body)];
        assert_eq!(evaluate_gate(&resolve_status(HEAD, "o/r", 7, &comments)), GateVerdict::Pass);

        comments[1].body = body.replace("Internal only", "");
        assert_eq!(
            evaluate_gate(&resolve_status(HEAD, "o/r", 7, &comments)),
            GateVerdict::Hold(vec![WaitingOn::MissingRowList])
        );
    }
}

#[test]
fn a_single_comment_not_applicable_without_its_row_list_holds() {
    let bare = marker("market", "not-applicable", HEAD, BLOCK);
    let bare = bare.split("\nVerdict:").next().unwrap();
    let comments = [mc(1, &marker("ee", "approve", HEAD, BLOCK)), mc(2, bare)];
    assert_eq!(
        evaluate_gate(&resolve_status(HEAD, "o/r", 7, &comments)),
        GateVerdict::Hold(vec![WaitingOn::MissingRowList])
    );
}

/// A post interrupted between the continuation and the marker is replayed,
/// leaving two identical continuations: they are one piece of evidence.
/// Copies that differ are not.
#[test]
fn a_replayed_post_leaves_identical_continuations_that_still_verify() {
    use super::ratification_markers::post_ee_review;
    use crate::role_runner::ratification_lane::MAX_VERDICT_CHARS;
    let sink = Sink::default();
    post_ee_review(&sink, &format!("{}\nadministrative", "x".repeat(MAX_VERDICT_CHARS)));
    let mut comments = posted_as_comments(&sink);
    assert_eq!(comments.len(), 2);
    let mut copy = comments[0].clone();
    copy.id -= 10;
    comments.push(copy);
    comments.push(mc(1, &marker("market", "not-applicable", HEAD, BLOCK)));
    let gate = |history: &[MarkerComment]| evaluate_gate(&resolve_status(HEAD, "o/r", 7, history));
    assert_eq!(gate(&comments), GateVerdict::Pass);

    let copy = &mut comments[2];
    copy.body = copy.body.replace("administrative", "something else");
    assert_eq!(gate(&comments), GateVerdict::Hold(vec![WaitingOn::UnknownEeClassification]));
}
