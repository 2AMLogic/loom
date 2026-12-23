//! Tests for the write-Worker route (#17593). Every Worker here is a stub:
//! a scripted [`Transport`], or one loopback socket for the header read.

#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use super::*;
use crate::fleet_curation_broker::{Answer, Broker, Reqwest, Transport};

/// The whole decision for one comment once the route is on: eligibility
/// first, so a comment that must stay direct makes no request at all.
fn offer_comment<T: Transport>(
    broker: &Broker<T>,
    sleep: &dyn Fn(Duration),
    nwo: &str,
    number: u64,
    is_pr: bool,
    caller_body: &str,
    sent: &str,
) -> Outcome<Commented> {
    if let Err(why) = comment_eligible(caller_body, sent) {
        return Outcome::Direct(why);
    }
    let (request, _) = comment_request(nwo, number, is_pr, sent);
    comment_result(send(broker, sleep, comment_op(is_pr), &request))
}

/// The whole decision for one filing once the route is on.
fn offer_issue<T: Transport>(
    settings: &Settings,
    broker: &Broker<T>,
    sleep: &dyn Fn(Duration),
    nwo: &str,
    title: &str,
    body: &str,
    labels: &[String],
) -> Outcome<Filed> {
    if let Err(why) = issue_eligible(settings, title, body, labels) {
        return Outcome::Direct(why);
    }
    let (request, _) = issue_request(nwo, title, body, labels);
    issue_result(send(broker, sleep, "create_issue", &request))
}

/// A stub Worker: answers from a script and records every request.
struct Stub {
    seen: Mutex<Vec<(String, String, Value)>>,
    answers: Vec<Result<Answer, String>>,
}

impl Stub {
    fn new(answers: Vec<Result<Answer, String>>) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            answers,
        }
    }

    /// A Worker that must never be asked.
    fn untouched() -> Self {
        Self::new(Vec::new())
    }

    fn requests(&self) -> Vec<(String, String, Value)> {
        self.seen.lock().unwrap().clone()
    }

    fn keys(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|(_, _, body)| body["idempotency_key"].as_str().unwrap().to_owned())
            .collect()
    }
}

impl Transport for Stub {
    fn post_json(&self, _: &str, _: &str, _: &str) -> Result<(u16, String), String> {
        panic!("the route reads Retry-After: it must call post_json_paced");
    }

    fn post_json_paced(&self, url: &str, key: &str, body: &str) -> Result<Answer, String> {
        let mut seen = self.seen.lock().unwrap();
        seen.push((url.to_owned(), key.to_owned(), serde_json::from_str(body).unwrap()));
        self.answers
            .get(seen.len() - 1)
            .cloned()
            .unwrap_or_else(|| panic!("unexpected Worker request #{}: {url}", seen.len()))
    }
}

fn answer(status: u16, body: Value, retry_after_s: Option<u64>) -> Result<Answer, String> {
    Ok(Answer {
        status,
        body: body.to_string(),
        retry_after_s,
    })
}

fn refused(status: u16, code: &str) -> Result<Answer, String> {
    answer(status, json!({"error": code, "detail": "why", "status": status}), None)
}

const COMMENT_URL: &str = "https://github.com/o/r/issues/7#issuecomment-1";

fn commented() -> Result<Answer, String> {
    answer(200, json!({"id": 1, "url": COMMENT_URL, "number": 7, "replayed": false}), None)
}

fn broker(stub: &Stub) -> Broker<&Stub> {
    Broker::with_transport("https://worker.test", "k-secret", stub)
}

/// Records the waits instead of sleeping.
#[derive(Default)]
struct Waits(RefCell<Vec<Duration>>);

impl Waits {
    fn total(&self) -> Duration {
        self.0.borrow().iter().sum()
    }
}

fn post(stub: &Stub, waits: &Waits, body: &str) -> Outcome<Commented> {
    let sleep = |d: Duration| waits.0.borrow_mut().push(d);
    offer_comment(&broker(stub), &sleep, "o/r", 7, false, body, body)
}

// ---------------------------------------------------------------------------
// Control markers are never routed.
// ---------------------------------------------------------------------------

/// One row per marker family, each with markers the code writes.
const FAMILIES: &[(&str, &[&str])] = &[
    (
        "lease",
        &[
            "<!-- loom:lease host=host-1 sweep=sweep-1 -->\nThis issue is being worked.",
            "<!-- loom:lease-yield host=host-1 -->",
            "<!-- loom:lease-renewed -->",
            "<!-- loom:pr-lease role=judge host=host-1 -->",
            "<!-- loom:pr-lease-released role=curator host=h sweep=s step=curator -->\nreleased",
            "<!-- loom:pr-lease-yield -->",
            "<!-- loom:claim-activity sweep=s -->",
            "<!-- loom:standdown sweep=s -->",
            "<!-- loom:reclaim -->",
            "<!-- loom:roll-step-release -->",
            "<!-- loom:roll-requeue -->",
        ],
    ),
    (
        "verdict",
        &[
            "Approved.\n\n<!-- loom:verdict-sha sha=abc verdict=approved -->",
            "<!-- loom:verdict-nonce n=1 -->",
            "<!-- loom:verdict-runtime claude -->",
            "<!-- loom:verdict-stale -->",
            "<!-- loom:verdict-equivalence kind=tree -->",
            "<!-- loom:ac-verified -->",
            "<!-- loom:review-reconciliation -->",
        ],
    ),
    (
        "park",
        &[
            "<!-- loom:park owner=curator -->\nBlocked on #3.",
            "<!-- loom:release-condition #3 closed -->",
            "<!-- loom:no-change-hold fp=1 -->",
            "<!-- loom:noop-hold-kind x -->",
            "<!-- loom:remainder-hold -->",
            "<!-- loom:hold-restored -->",
            "<!-- loom:permanent-block -->",
            "<!-- loom:recheck-interval 3600 -->",
        ],
    ),
    (
        "decision",
        &[
            "<!-- loom:operator-decision:start -->\n```decision\n{}\n```",
            "<!-- loom:operator-resolution id=1 -->",
            "<!-- loom:operator-attestation -->",
            "<!-- loom:premise-check verdict=true -->",
            "<!-- loom:ratification-key-request -->",
            "<!-- loom:direction-request -->",
            "Options:\n\n```decision\n{\"question\": \"which?\"}\n```\n",
            "~~~ decision\n{}\n~~~",
        ],
    ),
    (
        "loom",
        &[
            "<!-- loom:points=3 -->",
            "<!-- loom:estimate lines=20 files=1 -->",
            "<!-- loom:doctor-no-fix head=0123456789012345678901234567890123456789 -->",
            "<!-- loom:doctor-cycle-grant n=2 -->",
            "<!-- loom:base-conflict flagged -->",
            "<!-- loom:blocker-cleared:#12 -->",
            "<!-- loom:roster host=h -->",
            "<!-- loom:parent #5 -->",
            "<!-- loom:dashboard-link -->",
            "<!--loom:sequence 2 -->",
            "<!-- LOOM:Capability=x -->",
            "<!-- loom-managed-skill -->",
        ],
    ),
    (
        "role",
        &[
            "<!-- champion:proposal-escalated -->",
            "<!--champion:dep-cycle a b -->",
            "<!-- guide:triaged -->",
            "<!-- curator:enhanced -->",
            "<!-- judge:note -->",
            "<!-- ratify:1 -->",
            "<!-- RATIFY-KEY: abc -->",
        ],
    ),
    (
        "html-comment",
        &[
            "Done. <!-- a record this build has never heard of -->",
            "<!-- 2am-bot-issues bot comment key -->",
            "an unterminated <!-- one",
        ],
    ),
    (
        "record",
        &[
            "Needs a GPU host.\n\nloom:capability=gpu",
            "loom:points=5",
            "champion:capped-pr-parked: 12",
            "see curator:dep-recheck:3",
        ],
    ),
    (
        "phrase",
        &[
            "Champion Review: APPROVED",
            "Clear the hold.",
            "@champion please, lifting THIS hold.",
            "Cleared: done",
            "Lift.",
            "Overriding — tests passed",
            "Merge it anyway",
            "OK   to merge",
            "Proceed with the merge.",
            "proceed with merge",
            "**champion review: needs revision** — see below",
            "Blocked by: #12",
            "Park withdrawn: the blocker closed",
            "Auto-quarantined by loom-daemon (#3939)",
            "Watchdog gave up on this sweep (loom-daemon)",
            "## Changes Requested\n\nThe test is missing.",
            "**Approved** — ready to merge.",
            "\u{2705} looks right",
            "  \u{274c} two failures",
            "---\n*Automated by Champion role*",
            "Automated by Judge role",
            "## Orphan Recovery\n\nReleased the stale claim.",
            "hold-state head=abc",
            "conflict-route-disabled",
            "verdict=approved",
            "Depends on #12",
            "**Blocked by**: #3 and #4",
            "Requires #7 first",
        ],
    ),
];

#[test]
fn every_marker_family_is_recognised() {
    for (family, bodies) in FAMILIES {
        for body in *bodies {
            assert_eq!(control_marker(body), Some(*family), "{body:?}");
        }
    }
}

#[test]
fn a_comment_with_any_control_marker_never_reaches_the_worker() {
    for (family, bodies) in FAMILIES {
        for body in *bodies {
            // A stub with no answers panics on the first request.
            let stub = Stub::untouched();
            let waits = Waits::default();
            // The chokepoint's footer is added after the caller's body is
            // read, and must not be what decides.
            let sent =
                format!("{body}\n\n[loom dashboard](https://d/x)\n<!-- loom:dashboard-link -->\n");
            let sleep = |d: Duration| waits.0.borrow_mut().push(d);
            let out = offer_comment(&broker(&stub), &sleep, "o/r", 7, false, body, &sent);
            assert_eq!(out, Outcome::Direct(Direct::Control(family)), "{body:?}");
            assert!(stub.requests().is_empty(), "{body:?}");
        }
    }
}

#[test]
fn a_marker_is_control_wherever_it_sits_in_the_body() {
    for body in [
        "Quoting the record:\n\n```\n<!-- loom:lease host=h -->\n```\n",
        "> <!-- loom:verdict-sha sha=a verdict=approved -->",
        "see `<!-- loom:park -->` in the body",
        "prose first, then much later\n\n\n<!-- loom:standdown -->",
    ] {
        assert!(control_marker(body).is_some(), "{body:?}");
    }
    // A known family is named even behind an unknown hidden record.
    assert_eq!(control_marker("<!-- note -->\n<!-- loom:lease host=h -->"), Some("lease"));
}

#[test]
fn the_dispatch_bookkeeping_markers_are_all_leases() {
    for marker in crate::step_dispatch::input_fingerprint::BOOKKEEPING_MARKERS {
        assert_eq!(control_marker(&format!("{marker} x -->")), Some("lease"), "{marker}");
    }
}

/// Every `<!-- loom:…` marker spelled anywhere in the daemon's source keeps
/// a comment direct, so a marker family added later is covered without
/// anyone remembering this module.
#[test]
fn every_loom_marker_the_daemon_spells_stays_direct() {
    fn walk(dir: &std::path::Path, found: &mut std::collections::BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                for (at, _) in text.match_indices("<!-- loom:") {
                    let name: String = text[at + 5..]
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_'))
                        .collect();
                    found.insert(name);
                }
            }
        }
    }
    let mut names = std::collections::BTreeSet::new();
    walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut names);
    assert!(names.len() > 50, "the scan found only {} markers", names.len());
    for expected in [
        "loom:lease",
        "loom:verdict-sha",
        "loom:park",
        "loom:operator-decision:start",
    ] {
        assert!(names.contains(expected), "{expected} not found by the scan");
    }
    for name in &names {
        let body = format!("Some prose.\n\n<!-- {name} key=value -->\n");
        assert!(control_marker(&body).is_some(), "{name}");
        assert!(matches!(comment_eligible(&body, &body), Err(Direct::Control(_))), "{name}");
    }
}

#[test]
fn prose_is_not_a_control_marker() {
    for body in [
        "Looks good to me.",
        "This needs `loom:issue` before a Builder picks it up; see loom:curated too.",
        "Reproduced on main at abc123. PR #12 fixes it:\n\n```rust\nlet x = a < b;\n```\n",
        "The config is `forge.writeWorker.enabled`, default false. x <- y, a -> b.",
        "```json\n{\"decision\": 1}\n```",
        "The champion reviewed this; nothing is blocked by it.",
        "Champion: please look. This requires a rebase and depends on the CI fix.",
        "Fixed in #12; it was automated by the release script.",
        "I approved the plan; no changes were requested.",
    ] {
        assert_eq!(control_marker(body), None, "{body:?}");
        assert_eq!(comment_eligible(body, body), Ok(()), "{body:?}");
    }
}

// ---------------------------------------------------------------------------
// The routed write.
// ---------------------------------------------------------------------------

#[test]
fn an_ordinary_comment_goes_to_the_worker_op_for_its_kind() {
    for (is_pr, op) in [(false, "comment"), (true, "comment_pr")] {
        let stub = Stub::new(vec![commented()]);
        let out = offer_comment(&broker(&stub), &|_| {}, "2AMLogic/loom", 7, is_pr, "LGTM", "LGTM");
        assert_eq!(
            out,
            Outcome::Done(Commented {
                url: COMMENT_URL.into(),
                replayed: false
            })
        );
        let requests = stub.requests();
        assert_eq!(requests.len(), 1);
        let (url, key, body) = &requests[0];
        assert_eq!(url, &format!("https://worker.test/v1/{op}"));
        assert_eq!(key, "k-secret");
        // The repository keeps its spelling: the Worker's allowlist is
        // case-sensitive.
        assert_eq!(
            body,
            &json!({
                "repo": "2AMLogic/loom",
                "number": 7,
                "body": "LGTM",
                "idempotency_key": body["idempotency_key"],
            })
        );
        assert_eq!(body["idempotency_key"].as_str().unwrap().len(), 64);
    }
}

#[test]
fn the_comment_key_names_the_write_independently_of_the_sweep() {
    let key = |repo, n, pr, body| comment_request(repo, n, pr, body).1;
    let base = key("o/r", 7, false, "hello");
    assert_eq!(base, key("O/R", 7, false, "hello"));
    assert_ne!(base, key("o/other", 7, false, "hello"));
    assert_ne!(base, key("o/r", 8, false, "hello"));
    assert_ne!(base, key("o/r", 7, true, "hello"));
    assert_ne!(base, key("o/r", 7, false, "hello!"));
}

#[test]
fn the_issue_key_names_the_filing_and_no_run() {
    let labels = vec!["bug".to_string(), "loom:important".to_string()];
    let (request, key) = issue_request("o/r", "T", "B", &labels);
    assert_eq!(
        request,
        json!({"repo": "o/r", "title": "T", "body": "B", "labels": labels, "idempotency_key": key})
    );
    assert_eq!(key, issue_request("o/r", "T", "B", &labels).1);
    assert_ne!(key, issue_request("o/r", "T2", "B", &labels).1);
    assert_ne!(key, issue_request("o/r", "T", "B2", &labels).1);
    assert_ne!(key, issue_request("o/r", "T", "B", &labels[..1]).1);
    assert_ne!(key, issue_request("o/s", "T", "B", &labels).1);
}

// ---------------------------------------------------------------------------
// A throttle is waited on or reported retryable. Never direct.
// ---------------------------------------------------------------------------

fn throttled(retry_after_s: Option<u64>) -> Result<Answer, String> {
    answer(
        429,
        json!({"error": "rate_limited", "detail": "paced", "status": 429}),
        retry_after_s,
    )
}

#[test]
fn a_throttle_with_retry_after_is_waited_on_and_resent_with_the_same_key() {
    let stub = Stub::new(vec![throttled(Some(3)), throttled(Some(2)), commented()]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    assert!(matches!(out, Outcome::Done(_)), "{out:?}");
    assert_eq!(*waits.0.borrow(), vec![Duration::from_secs(3), Duration::from_secs(2)]);
    let keys = stub.keys();
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|k| k == &keys[0]), "every retry reuses the key");
    let requests = stub.requests();
    assert!(requests.iter().all(|r| r == &requests[0]), "and the same request");
}

#[test]
fn a_retry_after_in_the_body_is_honoured_when_the_header_is_absent() {
    let body = json!({"error": "rate_limited", "status": 429, "retry_after_s": 4});
    let stub = Stub::new(vec![answer(429, body, None), commented()]);
    let waits = Waits::default();
    assert!(matches!(post(&stub, &waits, "hello"), Outcome::Done(_)));
    assert_eq!(*waits.0.borrow(), vec![Duration::from_secs(4)]);
}

#[test]
fn a_throttle_longer_than_the_bound_is_reported_retryable_without_waiting() {
    let stub = Stub::new(vec![throttled(Some(MAX_WAIT.as_secs() + 1))]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    let Outcome::Retryable { retry_after_s, .. } = out else {
        panic!("{out:?}")
    };
    assert_eq!(retry_after_s, Some(MAX_WAIT.as_secs() + 1));
    assert!(waits.0.borrow().is_empty());
    assert_eq!(stub.requests().len(), 1);
}

#[test]
fn the_waits_of_one_call_never_exceed_the_bound() {
    let stub = Stub::new(vec![
        throttled(Some(20)),
        throttled(Some(20)),
        throttled(Some(20)),
    ]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    assert!(matches!(out, Outcome::Retryable { .. }), "{out:?}");
    assert_eq!(waits.total(), Duration::from_secs(40));
    assert!(waits.total() <= MAX_WAIT);
    assert_eq!(stub.requests().len(), 3);
}

#[test]
fn a_throttle_that_never_lifts_ends_retryable_after_the_last_attempt() {
    let stub = Stub::new(vec![
        throttled(Some(1)),
        throttled(Some(1)),
        throttled(Some(1)),
        throttled(Some(1)),
    ]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    assert!(matches!(out, Outcome::Retryable { .. }), "{out:?}");
    assert_eq!(stub.requests().len(), 4, "a bounded number of requests");
    assert_eq!(waits.0.borrow().len(), 3);
    let keys = stub.keys();
    assert!(keys.iter().all(|k| k == &keys[0]));
}

#[test]
fn a_throttle_naming_no_wait_is_retryable_at_once() {
    let stub = Stub::new(vec![throttled(None)]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    assert!(
        matches!(
            out,
            Outcome::Retryable {
                retry_after_s: None,
                ..
            }
        ),
        "{out:?}"
    );
    assert!(waits.0.borrow().is_empty());
}

#[test]
fn a_spent_daily_cap_is_retryable_and_names_its_reset() {
    let body = json!({
        "error": "quota_exceeded",
        "detail": "daily comments cap (2000) reached for fleet-roles-host-1",
        "status": 429,
        "reset_at": "2026-12-22T00:00:00.000Z",
    });
    // Even with a short Retry-After the cap is not waited on.
    let stub = Stub::new(vec![answer(429, body, Some(1))]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    let Outcome::Retryable { detail, .. } = out else {
        panic!("{out:?}")
    };
    assert!(detail.contains("quota_exceeded"), "{detail}");
    assert!(detail.contains("2026-12-22T00:00:00.000Z"), "{detail}");
    assert!(waits.0.borrow().is_empty());
    assert_eq!(stub.requests().len(), 1);
}

/// The Worker's throttle codes (2AMLogic/2am#10032): `write_paced` and
/// `writer_held` carry the wait in the header and in `retry_after`.
#[test]
fn the_workers_pacing_codes_are_waited_on_or_retryable_and_never_direct() {
    let paced = |code: &str, secs: u64, header: bool| {
        answer(
            429,
            json!({"error": code, "status": 429, "retry_after": secs, "hold_until": "2026-12-21T23:00:00Z"}),
            header.then_some(secs),
        )
    };
    for code in ["write_paced", "writer_held"] {
        // Short: waited on, from the body field alone too.
        for header in [true, false] {
            let stub = Stub::new(vec![paced(code, 5, header), commented()]);
            let waits = Waits::default();
            assert!(matches!(post(&stub, &waits, "hello"), Outcome::Done(_)), "{code}");
            assert_eq!(*waits.0.borrow(), vec![Duration::from_secs(5)], "{code}");
            assert_eq!(stub.keys()[0], stub.keys()[1], "{code}");
        }
        // Long (a place in line up to 900 s, a hold up to an hour).
        let stub = Stub::new(vec![paced(code, 900, true)]);
        let waits = Waits::default();
        let out = post(&stub, &waits, "hello");
        let Outcome::Retryable {
            retry_after_s,
            detail,
        } = out
        else {
            panic!("{code}: {out:?}")
        };
        assert_eq!(retry_after_s, Some(900), "{code}");
        assert!(detail.contains(code) && detail.contains("2026-12-21T23:00:00Z"), "{detail}");
        assert!(waits.0.borrow().is_empty());
    }
}

#[test]
fn an_unavailable_pacing_store_is_retryable_wrote_nothing_and_is_never_direct() {
    let down = || answer(503, json!({"error": "pacing_unavailable", "status": 503}), None);
    let stub = Stub::new(vec![down(), down(), down(), down()]);
    let out = post(&stub, &Waits::default(), "hello");
    assert!(matches!(out, Outcome::Retryable { .. }), "{out:?}");
    let keys = stub.keys();
    assert!(keys.len() == 4 && keys.iter().all(|k| k == &keys[0]));
    // And it recovers on the same key.
    let stub = Stub::new(vec![down(), commented()]);
    assert!(matches!(post(&stub, &Waits::default(), "hello"), Outcome::Done(_)));
}

#[test]
fn no_throttle_shape_ever_falls_back_to_the_direct_write() {
    let shapes: Vec<Vec<Result<Answer, String>>> = vec![
        vec![throttled(None)],
        vec![throttled(Some(600))],
        vec![throttled(Some(1)); 4],
        vec![answer(429, json!("not the documented shape"), None)],
        vec![Ok(Answer {
            status: 429,
            body: "<html>edge</html>".into(),
            retry_after_s: Some(900),
        })],
        vec![refused(429, "quota_exceeded")],
    ];
    for script in shapes {
        let stub = Stub::new(script);
        let out = post(&stub, &Waits::default(), "hello");
        assert!(matches!(out, Outcome::Retryable { .. }), "{out:?}");
    }
}

// ---------------------------------------------------------------------------
// A lost response is retried with the same key. Never direct.
// ---------------------------------------------------------------------------

#[test]
fn a_lost_response_is_resent_with_the_same_key() {
    let replay = answer(
        200,
        json!({"id": 1, "url": COMMENT_URL, "number": 7, "replayed": true, "recovered": true}),
        None,
    );
    let stub = Stub::new(vec![Err("send: connection reset".into()), replay]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    assert_eq!(
        out,
        Outcome::Done(Commented {
            url: COMMENT_URL.into(),
            replayed: true
        })
    );
    let keys = stub.keys();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1], "the retry cannot post twice");
    assert_eq!(*waits.0.borrow(), vec![FIRST_BACKOFF]);
}

#[test]
fn a_worker_5xx_is_retried_in_the_same_scope_then_requires_reconciliation() {
    let bad = || answer(502, json!({"error": "github_error", "request_id": "r1"}), None);
    let stub = Stub::new(vec![bad(), bad(), bad(), bad()]);
    let waits = Waits::default();
    let out = post(&stub, &waits, "hello");
    let Outcome::MayExist(detail) = out else {
        panic!("{out:?}")
    };
    assert!(detail.contains(&stub.keys()[0]), "{detail}");
    assert!(detail.contains("github_error"), "{detail}");
    assert_eq!(*waits.0.borrow(), vec![FIRST_BACKOFF, FIRST_BACKOFF * 2, FIRST_BACKOFF * 4]);
    let keys = stub.keys();
    assert_eq!(keys.len(), 4);
    assert!(keys.iter().all(|k| k == &keys[0]));
}

#[test]
fn uncertainty_survives_every_later_refusal_until_the_original_write_is_confirmed() {
    for last in [
        refused(403, "label_refused"),
        refused(503, "not_configured"),
        refused(401, "unauthorized"),
        refused(409, "idempotency_conflict"),
        throttled(Some(900)),
        answer(503, json!({"error": "pacing_unavailable"}), Some(900)),
    ] {
        let stub = Stub::new(vec![Err("response lost".into()), last]);
        let Outcome::MayExist(detail) = post(&stub, &Waits::default(), "hello") else {
            panic!("unconfirmed write escaped reconciliation")
        };
        assert_eq!(stub.keys().len(), 2);
        assert_eq!(stub.keys()[0], stub.keys()[1]);
        assert!(detail.contains(&stub.keys()[0]) && detail.contains("Reconcile"), "{detail}");
    }
}

#[test]
fn unknown_responses_are_never_permission_to_post_direct() {
    for reply in [
        refused(403, "upstream_error"),
        refused(302, "label_refused"),
        refused(422, "unknown"),
        answer(400, json!({"message":"gateway"}), None),
    ] {
        let stub = Stub::new(vec![reply]);
        assert!(matches!(post(&stub, &Waits::default(), "body"), Outcome::MayExist(_)));
        assert_eq!(stub.keys().len(), 1);
    }
}

// ---------------------------------------------------------------------------
// Policy refusals: the write is made direct. Rejected keys and conflicts fail.
// ---------------------------------------------------------------------------

#[test]
fn a_policy_refusal_makes_the_write_direct_after_one_request() {
    for (status, code) in [
        (403, "repo_not_allowed"),
        (403, "owner_not_allowed"),
        (403, "repo_not_installed"),
        (403, "private_repo_scope"),
        (403, "label_refused"),
        (403, "op_not_allowed"),
        (403, "control_comment_refused"),
        (400, "pr_target_rejected"),
        (400, "not_a_pull_request"),
        (400, "bad_request"),
        (404, "unknown_op"),
        (404, "pr_not_found"),
        (503, "not_configured"),
    ] {
        let stub = Stub::new(vec![refused(status, code)]);
        let waits = Waits::default();
        let out = post(&stub, &waits, "hello");
        let Outcome::Direct(why) = out else {
            panic!("{status} {code}: {out:?}")
        };
        assert_eq!(
            why,
            Direct::Refused {
                status,
                code: code.into(),
                detail: "why".into()
            }
        );
        assert_eq!(why.token(), "policy_refused");
        let note = why.note().unwrap();
        assert!(note.contains(code) && note.contains("writing direct"), "{note}");
        assert_eq!(stub.requests().len(), 1, "{code}");
        assert!(waits.0.borrow().is_empty(), "{code}");
    }
}

#[test]
fn a_rejected_key_or_a_conflict_fails_and_is_never_direct() {
    for (status, code) in [(401, "unauthorized"), (409, "idempotency_conflict")] {
        let stub = Stub::new(vec![refused(status, code)]);
        let out = post(&stub, &Waits::default(), "hello");
        let Outcome::Failed(why) = out else {
            panic!("{status}: {out:?}")
        };
        assert!(why.contains(code), "{why}");
        assert!(!why.contains("k-secret"));
        assert_eq!(stub.requests().len(), 1);
    }
}

#[test]
fn a_success_the_route_cannot_read_fails_rather_than_posting_again() {
    let stub = Stub::new(vec![answer(200, json!({"id": 1}), None)]);
    assert!(matches!(post(&stub, &Waits::default(), "hello"), Outcome::MayExist(_)));
    let stub = Stub::new(vec![Ok(Answer {
        status: 200,
        body: "ok".into(),
        retry_after_s: None,
    })]);
    assert!(matches!(post(&stub, &Waits::default(), "hello"), Outcome::MayExist(_)));
}

#[test]
fn a_comment_outside_the_workers_limits_stays_direct_without_a_request() {
    let stub = Stub::untouched();
    let long = "x".repeat(60_001);
    for (body, token) in [("   \n", "shape"), (long.as_str(), "shape")] {
        let out = post(&stub, &Waits::default(), body);
        let Outcome::Direct(why) = out else {
            panic!("{out:?}")
        };
        assert_eq!(why.token(), token);
    }
    assert!(stub.requests().is_empty());
}

// ---------------------------------------------------------------------------
// Proposal issues.
// ---------------------------------------------------------------------------

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|l| (*l).to_string()).collect()
}

#[test]
fn a_filing_the_policy_carries_goes_to_create_issue() {
    let stub = Stub::new(vec![answer(
        200,
        json!({"number": 41, "url": "https://github.com/o/r/issues/41", "dropped_labels": ["nope"], "replayed": false}),
        None,
    )]);
    let wanted = labels(&["bug", "loom:important"]);
    let out = offer_issue(&Settings::default(), &broker(&stub), &|_| {}, "o/r", "T", "B", &wanted);
    assert_eq!(
        out,
        Outcome::Done(Filed {
            number: 41,
            url: "https://github.com/o/r/issues/41".into(),
            replayed: false,
            dropped_labels: vec!["nope".into()],
        })
    );
    let requests = stub.requests();
    assert_eq!(requests[0].0, "https://worker.test/v1/create_issue");
    assert_eq!(requests[0].2["labels"], json!(["bug", "loom:important"]));
    assert_eq!(requests[0].2["title"], "T");
}

#[test]
fn a_filing_with_a_loom_label_the_worker_does_not_set_stays_direct_unasked() {
    // What `create-issue.sh` sends by default, and what the proposal roles
    // send: none is on the Worker's create list for a basic caller.
    for wanted in [
        labels(&["loom:triage"]),
        labels(&["bug", "loom:architect"]),
        labels(&["loom:hermit"]),
        labels(&["loom:important", "loom:triage"]),
        labels(&["LOOM:Epic"]),
        labels(&["loom : triage"]),
    ] {
        let stub = Stub::untouched();
        let out =
            offer_issue(&Settings::default(), &broker(&stub), &|_| {}, "o/r", "T", "B", &wanted);
        assert!(matches!(out, Outcome::Direct(Direct::Label(_))), "{wanted:?}: {out:?}");
        assert!(stub.requests().is_empty());
    }
}

#[test]
fn widening_the_worker_label_list_does_not_authorize_proposal_authorship() {
    let config = json!({"forge": {"writeWorker": {
        "enabled": true,
        "createLabels": ["loom:triage", " Loom:Epic ", "loom:hermit", "loom:important"],
    }}});
    let settings = Settings::from_config(&config, None);
    for proposal in ["loom:triage", "LOOM:EPIC", "loom : hermit"] {
        let stub = Stub::untouched();
        let wanted = labels(&["loom:important", proposal]);
        let out = offer_issue(&settings, &broker(&stub), &|_| {}, "o/r", "T", "B", &wanted);
        assert!(matches!(out, Outcome::Direct(Direct::ProposalAuthor(_))), "{out:?}");
        assert!(stub.requests().is_empty());
    }
    // The list replaces the default: what it leaves out stays direct.
    assert!(matches!(
        issue_eligible(&settings, "T", "B", &labels(&["loom:very-important"])),
        Err(Direct::Label(_))
    ));
}

#[test]
fn a_label_the_worker_refuses_anyway_files_direct() {
    let stub = Stub::new(vec![refused(403, "label_refused")]);
    let out = offer_issue(
        &Settings::default(),
        &broker(&stub),
        &|_| {},
        "o/r",
        "T",
        "B",
        &labels(&["loom:important"]),
    );
    assert!(matches!(out, Outcome::Direct(Direct::Refused { .. })), "{out:?}");
}

#[test]
fn a_paced_filing_is_retryable_and_a_rerun_sends_the_same_key() {
    let wanted = labels(&["loom:important"]);
    let first = Stub::new(vec![throttled(Some(120))]);
    let out = offer_issue(&Settings::default(), &broker(&first), &|_| {}, "o/r", "T", "B", &wanted);
    assert!(
        matches!(
            out,
            Outcome::Retryable {
                retry_after_s: Some(120),
                ..
            }
        ),
        "{out:?}"
    );
    let ok = answer(200, json!({"number": 1, "url": "https://github.com/o/r/issues/1"}), None);
    let second = Stub::new(vec![ok]);
    let out =
        offer_issue(&Settings::default(), &broker(&second), &|_| {}, "o/r", "T", "B", &wanted);
    assert!(matches!(out, Outcome::Done(_)));
    assert_eq!(first.keys(), second.keys());
}

#[test]
fn a_filing_outside_the_workers_limits_stays_direct() {
    let s = Settings::default();
    let none = labels(&[]);
    assert_eq!(issue_eligible(&s, "T", "B", &none), Ok(()));
    assert!(matches!(
        issue_eligible(&s, &"t".repeat(257), "B", &none),
        Err(Direct::Shape(_))
    ));
    assert!(matches!(
        issue_eligible(&s, "T", &"b".repeat(60_001), &none),
        Err(Direct::Shape(_))
    ));
    let many: Vec<String> = (0..11).map(|i| format!("l{i}")).collect();
    assert!(matches!(issue_eligible(&s, "T", "B", &many), Err(Direct::Shape(_))));
}

// ---------------------------------------------------------------------------
// Off by default.
// ---------------------------------------------------------------------------

#[test]
fn the_route_is_off_unless_configuration_turns_it_on() {
    assert!(!Settings::default().enabled);
    assert!(!Settings::from_config(&Value::Null, None).enabled);
    assert!(!Settings::from_config(&json!({"forge": {"gateway": {}}}), None).enabled);
    // Only a boolean true turns it on.
    for off in [json!("true"), json!(1), json!(null), json!(false)] {
        let config = json!({"forge": {"writeWorker": {"enabled": off}}});
        assert!(!Settings::from_config(&config, None).enabled, "{config}");
    }
    let on = json!({"forge": {"writeWorker": {"enabled": true}}});
    let settings = Settings::from_config(&on, None);
    assert!(settings.enabled);
    assert_eq!(settings.create_labels, vec!["loom:important", "loom:very-important"]);
}

#[test]
fn the_environment_switch_overrides_the_config_either_way() {
    let on = json!({"forge": {"writeWorker": {"enabled": true}}});
    for off in ["0", "false", "off", " OFF "] {
        assert!(!Settings::from_config(&on, Some(off)).enabled, "{off:?}");
    }
    for value in ["1", "true", "on", "TRUE"] {
        assert!(Settings::from_config(&Value::Null, Some(value)).enabled, "{value:?}");
    }
    for ignored in ["", "yes", "2"] {
        assert!(Settings::from_config(&on, Some(ignored)).enabled, "{ignored:?}");
        assert!(!Settings::from_config(&Value::Null, Some(ignored)).enabled, "{ignored:?}");
    }
}

#[test]
fn the_silent_reasons_say_nothing_and_the_others_name_the_cause() {
    assert_eq!(Direct::Disabled.note(), None);
    assert_eq!(Direct::NotGithub.note(), None);
    assert_eq!(Direct::Control("lease").note(), None);
    let no_key = Direct::NoKey("no fleet-roles caller key".into())
        .note()
        .unwrap();
    assert!(no_key.contains(ENABLED_KEY) && no_key.contains("writing direct"), "{no_key}");
    let label = Direct::Label("loom:triage".into()).note().unwrap();
    assert!(label.contains("loom:triage") && label.contains(CREATE_LABELS_KEY), "{label}");
    let message = retryable_message("the comment", Some(30), "paced");
    assert!(message.contains("in about 30s") && message.contains("same idempotency key"));
    assert!(message.contains("not sent direct"));
}

// ---------------------------------------------------------------------------
// The agent front's argv.
// ---------------------------------------------------------------------------

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_string()).collect()
}

#[test]
fn the_front_reads_a_plain_comment() {
    assert_eq!(
        parse_front_comment(&argv(&["issue", "comment", "12", "--body", "hi"])),
        Some(FrontComment {
            is_pr: false,
            number: 12,
            repo: None,
            body: FrontBody::Text("hi".into()),
        })
    );
    assert_eq!(
        parse_front_comment(&argv(&["pr", "comment", "-R", "o/r", "-F", "/tmp/b.md", "9"])),
        Some(FrontComment {
            is_pr: true,
            number: 9,
            repo: Some("o/r".into()),
            body: FrontBody::File("/tmp/b.md".into()),
        })
    );
    assert_eq!(
        parse_front_comment(&argv(&["issue", "comment", "3", "--repo=o/r", "--body=a=b"])),
        Some(FrontComment {
            is_pr: false,
            number: 3,
            repo: Some("o/r".into()),
            body: FrontBody::Text("a=b".into()),
        })
    );
    assert_eq!(
        parse_front_comment(&argv(&[
            "pr",
            "comment",
            "https://github.com/o/r/pull/44",
            "-b",
            "hi"
        ])),
        Some(FrontComment {
            is_pr: true,
            number: 44,
            repo: Some("o/r".into()),
            body: FrontBody::Text("hi".into()),
        })
    );
}

#[test]
fn the_front_leaves_every_other_shape_to_gh() {
    for words in [
        // Not a comment.
        vec!["issue", "view", "12"],
        vec!["pr", "create", "--title", "t", "--body", "b"],
        vec!["pr", "review", "12", "--approve", "--body", "b"],
        vec!["issue", "create", "--title", "t", "--body", "b"],
        vec!["api", "repos/o/r/issues/1/comments", "-f", "body=x"],
        // An edit, a delete, an editor, a browser.
        vec!["issue", "comment", "12", "--edit-last", "--body", "b"],
        vec!["pr", "comment", "12", "--delete-last", "--yes"],
        vec!["issue", "comment", "12", "--editor"],
        vec!["issue", "comment", "12", "--web"],
        vec!["pr", "comment", "12", "--create-if-none", "--body", "b"],
        // No body, a body on stdin, two bodies.
        vec!["issue", "comment", "12"],
        vec!["issue", "comment", "12", "--body-file", "-"],
        vec!["issue", "comment", "12", "-F", "-"],
        vec!["issue", "comment", "12", "--body", "a", "--body-file", "f"],
        vec!["issue", "comment", "12", "--body"],
        // A target `gh` resolves itself, or more than one.
        vec!["pr", "comment", "--body", "b"],
        vec!["pr", "comment", "my-branch", "--body", "b"],
        vec!["issue", "comment", "12", "13", "--body", "b"],
        // Another host, a URL that disagrees with --repo, a malformed repo.
        vec![
            "issue",
            "comment",
            "https://ghe.example.com/o/r/issues/1",
            "--body",
            "b",
        ],
        vec![
            "issue",
            "comment",
            "https://github.com/o/r/issues/1",
            "-R",
            "o/s",
            "--body",
            "b",
        ],
        vec![
            "issue",
            "comment",
            "12",
            "-R",
            "ghe.example.com/o/r",
            "--body",
            "b",
        ],
        vec![
            "issue",
            "comment",
            "https://github.com/o/r/milestones/12",
            "-b",
            "b",
        ],
        vec![
            "pr",
            "comment",
            "https://github.com/o/r/issues/12",
            "-b",
            "b",
        ],
        vec![
            "issue",
            "comment",
            "https://github.com/o/r/pull/12",
            "-b",
            "b",
        ],
        vec![
            "pr",
            "comment",
            "https://github.com/o/r/pull/12/files/4",
            "-b",
            "b",
        ],
        vec!["pr", "comment", "https://github.com/o/r/pull/+1", "-b", "b"],
        vec!["issue", "comment", "0", "-b", "b"],
        // A short-flag cluster this does not model.
        vec!["issue", "comment", "12", "-bhello"],
        vec!["issue"],
        vec![],
    ] {
        assert_eq!(parse_front_comment(&argv(&words)), None, "{words:?}");
    }
}

// ---------------------------------------------------------------------------
// The real transport against a loopback stub Worker.
// ---------------------------------------------------------------------------

/// Serve `responses` in order on a loopback socket, one connection each, and
/// return the base URL and the requests as they arrive.
fn loopback_worker(responses: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let n = stream.read(&mut chunk).unwrap();
                raw.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            let (name, value) = l.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            requests.push(String::from_utf8_lossy(&raw).into_owned());
            stream.write_all(response.as_bytes()).unwrap();
        }
        requests
    });
    (base, handle)
}

fn http(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    )
}

#[test]
fn the_real_transport_reads_retry_after_and_resends_the_same_key() {
    let throttle = http(
        "429 Too Many Requests",
        "Retry-After: 7\r\n",
        r#"{"error":"rate_limited","detail":"paced","status":429}"#,
    );
    let done = http(
        "200 OK",
        "",
        &json!({"id": 1, "url": COMMENT_URL, "number": 7, "replayed": false}).to_string(),
    );
    let (base, worker) = loopback_worker(vec![throttle, done]);
    let broker = Broker::with_transport(base, "k-secret", Reqwest);
    let waits = Waits::default();
    let sleep = |d: Duration| waits.0.borrow_mut().push(d);
    let out = offer_comment(&broker, &sleep, "o/r", 7, false, "hello", "hello");
    assert_eq!(
        out,
        Outcome::Done(Commented {
            url: COMMENT_URL.into(),
            replayed: false
        })
    );
    assert_eq!(*waits.0.borrow(), vec![Duration::from_secs(7)]);
    let requests = worker.join().unwrap();
    assert_eq!(requests.len(), 2);
    let key = comment_request("o/r", 7, false, "hello").1;
    for request in &requests {
        assert!(request.starts_with("POST /v1/comment HTTP/1.1"), "{request}");
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer k-secret"));
        assert!(request.contains(&key), "{request}");
    }
}

#[test]
fn the_real_transport_reports_no_wait_when_the_header_is_absent_or_a_date() {
    for header in ["", "Retry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\n"] {
        let (base, worker) = loopback_worker(vec![http(
            "429 Too Many Requests",
            header,
            r#"{"error":"rate_limited"}"#,
        )]);
        let answer = Reqwest
            .post_json_paced(&format!("{base}/v1/comment"), "k", "{}")
            .unwrap();
        assert_eq!((answer.status, answer.retry_after_s), (429, None), "{header:?}");
        worker.join().unwrap();
    }
}
