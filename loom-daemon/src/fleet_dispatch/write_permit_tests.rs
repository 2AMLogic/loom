//! The worker's write-permit tier against a real loopback server (#17578).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::super::test_server::TestServer;
use super::super::worker::reset_for_test;
use super::*;
use serde_json::json;
use serial_test::serial;
use tempfile::tempdir;

fn enable(root: &Path, url: &str, enabled: bool) {
    crate::sweep_registry::test_support::write_config(
        root,
        &json!({"fleetDispatch": {"enabled": enabled, "url": url}}).to_string(),
    );
}

fn granting() -> TestServer {
    TestServer::start(|path, _| match path {
        proto::WRITE_PERMIT_PATH => (200, json!({"server_epoch":"e1","granted":true})),
        _ => (200, json!({"server_epoch":"e1","known":false})),
    })
}

fn queued() -> TestServer {
    TestServer::start(|_, _| {
        (
            200,
            json!({"server_epoch":"e1","granted":false,"reason":"write_queued","retry_after_s":1}),
        )
    })
}

fn probing() -> TestServer {
    TestServer::start(|path, _| match path {
        proto::WRITE_PERMIT_PATH => {
            (200, json!({"server_epoch":"e1","granted":true,"permit_id":"write-1"}))
        }
        _ => (200, json!({"server_epoch":"e1","known":false})),
    })
}

#[test]
#[serial]
fn with_fleet_mode_off_nothing_is_asked() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), false);
    let before = fallbacks();
    let answer = acquire(dir.path(), "app-1", Class::Verdict, Duration::from_secs(1));
    assert_eq!(answer, Answer::Off);
    assert!(answer.may_write());
    assert!(server.requests().is_empty(), "{:?}", server.requests());
    assert_eq!(fallbacks(), before, "off is not a fallback");
}

/// A grant lets the write go, and the captain is asked in the wire's terms:
/// the caller's host, the writer identity and the class.
#[test]
#[serial]
fn a_grant_lets_the_write_go() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let answer = acquire(dir.path(), "app-4486636", Class::Proposal, Duration::from_secs(1));
    assert_eq!(answer, Answer::Granted { permit: None });
    assert!(answer.may_write());
    let asked = server.requests_to(proto::WRITE_PERMIT_PATH);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["writer"], "app-4486636");
    assert_eq!(asked[0]["class"], "proposal");
    assert_eq!(asked[0]["host_id"], worker::host_id());
}

/// A grant that is the hold's one probe carries a permit, answered by a
/// release when its write landed and by a content-creation refusal when
/// GitHub refused it.
#[test]
#[serial]
fn a_probe_permit_is_answered_both_ways() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = probing();
    enable(dir.path(), &server.url(), true);
    let Answer::Granted {
        permit: Some(permit),
    } = acquire(dir.path(), "app-1", Class::Verdict, Duration::from_secs(1))
    else {
        panic!("a probe permit");
    };
    assert_eq!(permit.id, "write-1");
    done(&permit, true, None);
    done(&permit, false, Some(60));
    let released = server.requests_to(proto::RELEASE_PATH);
    assert_eq!(released.len(), 1);
    assert_eq!(released[0]["assignment_id"], "write-1");
    assert_eq!(released[0]["outcome"], "success");
    let refused = server.requests_to(proto::REFUSE_PATH);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["assignment_id"], "write-1");
    assert_eq!(refused[0]["reason"], crate::writer_limit::CONTENT_BLOCK_OUTCOME);
    assert_eq!(refused[0]["retry_after_s"], 60);
}

#[test]
#[serial]
fn an_identity_out_past_the_wait_defers_and_never_falls_open() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = queued();
    enable(dir.path(), &server.url(), true);
    let before = fallbacks();
    let started = Instant::now();
    let answer = acquire(dir.path(), "app-1", Class::Verdict, Duration::from_millis(300));
    assert_eq!(
        answer,
        Answer::Wait {
            reason: "write_queued".into(),
            retry_after_s: Some(1),
        }
    );
    assert!(!answer.may_write());
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    // The captain said 1 s, past the 300 ms budget: no earlier re-ask.
    assert_eq!(server.requests_to(proto::WRITE_PERMIT_PATH).len(), 1);
    assert_eq!(fallbacks(), before, "a refusal is an answer, not a fallback");
    assert_eq!(super::super::worker::mode(), Mode::Normal);
    // A zero wait still asks once.
    reset_for_test();
    let answer = acquire(dir.path(), "app-1", Class::Verdict, Duration::ZERO);
    assert!(matches!(answer, Answer::Wait { .. }));
    assert_eq!(server.requests_to(proto::WRITE_PERMIT_PATH).len(), 2);
}

#[test]
#[serial]
fn an_unreachable_captain_fails_open_and_is_counted() {
    reset_for_test();
    let dir = tempdir().unwrap();
    enable(dir.path(), &TestServer::dead_url(), true);
    let before = fallbacks();
    let answer = acquire(dir.path(), "app-1", Class::Verdict, Duration::from_secs(5));
    assert_eq!(
        answer,
        Answer::FailOpen {
            reason: "transport".into()
        }
    );
    assert!(answer.may_write(), "the write goes unpaced");
    assert_eq!(fallbacks(), before + 1);
}

/// #18046: the span of a write that goes unpaced names its class and, when
/// the asking site has one, its operation.
#[test]
#[serial]
fn an_unpaced_writes_span_identifies_the_write() {
    reset_for_test();
    let dir = tempdir().unwrap();
    enable(dir.path(), &TestServer::dead_url(), true);
    let (answer, captured) = crate::observability::ops::capture::capture(|| {
        acquire_for(
            dir.path(),
            "app-1",
            Class::Verdict,
            Some("verdict.stale_comment"),
            Duration::from_secs(5),
        )
    });
    assert!(matches!(answer, Answer::FailOpen { .. }), "{answer:?}");
    let span = captured
        .spans
        .iter()
        .find(|s| s.attributes.contains_key("loom.fleet_dispatch.write_class"))
        .expect("the fail-open is spanned");
    assert_eq!(span.attributes["loom.fleet_dispatch.result"], "error");
    assert_eq!(span.attributes["loom.fleet_dispatch.write_class"], "verdict");
    assert_eq!(span.attributes["loom.fleet_dispatch.operation"], "verdict.stale_comment");
}

/// A refusal stands when the re-ask fails: a hold never turns into leave to
/// write. A time past the wait budget is returned at once.
#[test]
#[serial]
fn an_error_after_a_refusal_stays_a_wait() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let asks = std::sync::atomic::AtomicUsize::new(0);
    let server = TestServer::start(move |_, _| {
        if asks.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                200,
                json!({"server_epoch":"e1","granted":false,"reason":"write_held","retry_after_s":1}),
            )
        } else {
            (503, json!({}))
        }
    });
    enable(dir.path(), &server.url(), true);
    let before = fallbacks();
    let answer = acquire(dir.path(), "app-1", Class::Verdict, Duration::from_secs(5));
    assert_eq!(
        answer,
        Answer::Wait {
            reason: "write_held".into(),
            retry_after_s: Some(1),
        }
    );
    assert_eq!(server.requests_to(proto::WRITE_PERMIT_PATH).len(), 2);
    assert_eq!(fallbacks(), before);
}

#[test]
fn the_class_reads_from_its_wire_token() {
    assert_eq!(class_of("verdict"), Some(Class::Verdict));
    assert_eq!(class_of("proposal"), Some(Class::Proposal));
    assert_eq!(class_of("letter"), None);
}

fn words(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|s| s.to_string()).collect()
}

fn class_of_argv(argv: &[&str], intent: AccessIntent, forge_op: Option<&str>) -> Option<Class> {
    class_for_argv(&words(argv), intent, forge_op)
}

use crate::gh_invocation::AccessIntent;

/// The one rule the facade and the `gh` front share: every content-creating
/// argv asks, an issue creation as a `proposal`, the rest — a comment, a
/// review, a review comment, a PR creation, a close that leaves a comment,
/// a merge — as a `verdict`; a read, a label edit and a body edit ask nothing,
/// whatever a site declared.
#[test]
fn the_class_reads_from_what_the_argv_sends() {
    let w = AccessIntent::Write;
    let r = AccessIntent::Read;
    assert_eq!(
        class_of_argv(&["issue", "create", "--title", "t"], w, None),
        Some(Class::Proposal)
    );
    assert_eq!(
        class_of_argv(&["api", "--method", "POST", "repos/o/r/issues"], w, None),
        Some(Class::Proposal)
    );
    assert_eq!(
        class_of_argv(&["api", "graphql"], w, Some("issue.create")),
        Some(Class::Proposal),
        "an inventoried issue creation over GraphQL"
    );
    for argv in [
        &["pr", "comment", "7", "--body", "x"][..],
        &["issue", "comment", "7", "--body", "x"][..],
        &["pr", "create", "--title", "t"][..],
        &["pr", "review", "7", "--approve"][..],
        &["api", "-X", "POST", "repos/o/r/pulls/7/comments"][..],
        &["api", "-X", "POST", "repos/o/r/pulls/7/comments/3/replies"][..],
        &["api", "repos/o/r/issues/7/comments", "--input", "f.json"][..],
        &["api", "graphql"][..],
    ] {
        let forge_op = (argv.len() == 2).then_some("comment.create");
        assert_eq!(class_of_argv(argv, w, forge_op), Some(Class::Verdict), "{argv:?}");
    }
    // The sanctioned merge path: its PUT, and the porcelain.
    for argv in [
        &[
            "api",
            "repos/o/r/pulls/7/merge",
            "-X",
            "PUT",
            "-f",
            "merge_method=squash",
        ][..],
        &["pr", "merge", "7", "--squash"][..],
    ] {
        assert_eq!(class_of_argv(argv, w, None), Some(Class::Verdict), "{argv:?}");
    }
    // Not content creation: a read, a label or body edit, a close, a
    // release, a delete — and a declared write whose argv only reads.
    for argv in [
        &["pr", "view", "7", "--json", "state"][..],
        &["api", "repos/o/r/pulls/7"][..],
        &["issue", "edit", "7", "--add-label", "x"][..],
        &["pr", "edit", "7", "--add-label", "x", "--remove-label", "y"][..],
        &["api", "-X", "PATCH", "repos/o/r/issues/7"][..],
        &["issue", "close", "7"][..],
        &["api", "-X", "DELETE", "repos/o/r/issues/comments/1"][..],
        &["api", "-X", "PUT", "repos/o/r/pulls/7/labels"][..],
        &["api", "-X", "PUT", "repos/o/r/pulls/7/update-branch"][..],
    ] {
        assert_eq!(class_of_argv(argv, w, None), None, "{argv:?}");
        assert_eq!(class_of_argv(argv, r, None), None, "{argv:?}");
    }
}

/// A granted write is answered: landed, a release; refused as content
/// creation, the refusal with its `Retry-After`. Nothing is answered when
/// there is no permit to answer.
#[test]
#[serial]
fn a_held_permit_is_answered_both_ways() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = probing();
    enable(dir.path(), &server.url(), true);
    let Answer::Granted {
        permit: Some(permit),
    } = acquire(dir.path(), "app-1", Class::Verdict, Duration::from_secs(1))
    else {
        panic!("a probe permit")
    };
    settle(
        &None,
        Settled::Blocked {
            retry_after_s: Some(9),
        },
    );
    assert!(
        server.requests_to(proto::RELEASE_PATH).is_empty()
            && server.requests_to(proto::REFUSE_PATH).is_empty(),
        "nothing to answer"
    );
    settle(&Some(permit.clone()), Settled::Landed);
    settle(
        &Some(permit),
        Settled::Blocked {
            retry_after_s: Some(90),
        },
    );
    let released = server.requests_to(proto::RELEASE_PATH);
    assert_eq!(released.len(), 1);
    assert_eq!(released[0]["assignment_id"], "write-1");
    assert_eq!(released[0]["outcome"], "success");
    let refused = server.requests_to(proto::REFUSE_PATH);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["assignment_id"], "write-1");
    assert_eq!(refused[0]["reason"], crate::writer_limit::CONTENT_BLOCK_OUTCOME);
    assert_eq!(refused[0]["retry_after_s"], 90);
}

/// What a `gh` call's exit and stderr say: only the content-creation block
/// is a block; an unrelated failure reached GitHub, so the permit is
/// released and the failure keeps its ordinary error path.
#[test]
fn only_the_content_block_settles_blocked() {
    let block = "gh: You have exceeded a secondary rate limit and have been temporarily blocked \
                 from content creation. Please wait a few minutes before you try again. (HTTP 403; \
                 retry-after: 60)";
    assert_eq!(
        Settled::of(false, block),
        Settled::Blocked {
            retry_after_s: Some(60)
        }
    );
    assert_eq!(
        Settled::of(false, "HTTP 403: Resource not accessible by integration"),
        Settled::Landed
    );
    assert_eq!(Settled::of(false, "gh: Not Found (HTTP 404)"), Settled::Landed);
    assert_eq!(Settled::of(true, block), Settled::Landed);
    assert_eq!(Settled::of(true, ""), Settled::Landed);
}

/// The deferral is recognizable in the text a `String`-typed caller gets.
#[test]
fn the_deferral_is_recognizable_in_text() {
    let u = crate::cmd_out::Unavailable::WriteDeferred {
        reason: "write_queued".into(),
        retry_after_s: Some(30),
    };
    let text = format!("gh api (comment on o/r#3) failed: {u}");
    assert!(Settled::is_deferral(&text), "{text}");
    assert!(text.contains("retry after 30s"));
    assert!(text.contains(DEFERRED_TOKEN));
    assert!(!Settled::is_deferral("gh api failed: HTTP 404"));
    assert_eq!(EXIT_DEFERRED, 75);
}
