//! The facade asks the captain for a content-creating write's permit before
//! it is sent (#17578): a stub captain (`fleet_dispatch::test_server`), a
//! stub `gh` that records what reached it, and the entry points a write
//! takes — the daemon's own spawns, `forge comment`, `forge create-issue`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::fleet_dispatch::proto;
use crate::fleet_dispatch::test_server::TestServer;
use crate::fleet_dispatch::worker::reset_for_test;
use crate::fleet_dispatch::write_budget::Class;
use crate::fleet_dispatch::write_permit::{self, Answer, Settled};
use serde_json::json;
use serial_test::serial;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

fn enable(root: &std::path::Path, url: &str, enabled: bool) {
    write_permit::enable_for_test();
    crate::sweep_registry::test_support::write_config(
        root,
        &json!({"fleetDispatch": {"enabled": enabled, "url": url}}).to_string(),
    );
}

fn captain(answer: fn() -> serde_json::Value) -> TestServer {
    TestServer::start(move |path, _| match path {
        proto::WRITE_PERMIT_PATH => (200, answer()),
        _ => (200, json!({"server_epoch":"e1","known":false})),
    })
}

fn granted() -> serde_json::Value {
    json!({"server_epoch":"e1","granted":true,"permit_id":"w-7"})
}

fn held() -> serde_json::Value {
    json!({"server_epoch":"e1","granted":false,"reason":"write_held","retry_after_s":3600})
}

fn queued() -> serde_json::Value {
    json!({"server_epoch":"e1","granted":false,"reason":"write_queued","retry_after_s":3600})
}

/// A stub `gh` that records its argv and answers with `body`.
fn gh(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let calls = dir.join("calls");
    crate::gh_invocation::test_support::stub(
        dir,
        name,
        &format!("printf '%s\\n' \"$*\" >> '{}'\n{body}", calls.display()),
    )
}

fn spawn_count(dir: &std::path::Path) -> usize {
    std::fs::read_to_string(dir.join("calls"))
        .map(|c| c.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

fn comment(dir: &std::path::Path, program: &std::path::Path) -> crate::cmd_out::CmdOutcome {
    GhInvocation::new(
        Operation::new("pr_lease.comment"),
        AccessIntent::Write,
        GhTarget::None,
        TIMEOUT,
    )
    .forge_op(crate::forge_call_stats::ops::COMMENT_CREATE)
    .program(program)
    .current_dir(dir)
    .args([
        "api",
        "-X",
        "POST",
        "repos/o/r/issues/3/comments",
        "-f",
        "body=hi",
    ])
    .run()
}

/// The entry point itself: `forge comment`'s POST through the stub captain
/// and the stub GitHub. Held or queued, nothing reaches GitHub and the
/// caller gets a deferral it can tell from a failure; granted, one write
/// goes and its permit is answered with a release.
#[test]
#[serial]
fn a_comment_asks_first_and_is_not_sent_while_the_captain_holds_it() {
    reset_for_test();
    for refuse in [held(), queued()] {
        let dir = tempfile::tempdir().unwrap();
        let server = TestServer::start(move |path, _| match path {
            proto::WRITE_PERMIT_PATH => (200, refuse.clone()),
            _ => (200, json!({"server_epoch":"e1","known":false})),
        });
        enable(dir.path(), &server.url(), true);
        let out = comment(dir.path(), &gh(dir.path(), "gh", "printf created"));
        let Err(u) = out.into_result() else {
            panic!("nothing may be sent while the captain says to wait")
        };
        assert!(matches!(u, crate::cmd_out::Unavailable::WriteDeferred { .. }), "{u:?}");
        assert!(Settled::is_deferral(&u.to_string()), "{u}");
        assert_eq!(spawn_count(dir.path()), 0, "zero GitHub writes");
        let asked = server.requests_to(proto::WRITE_PERMIT_PATH);
        assert_eq!(asked.len(), 1, "asked once; the wait was past the budget");
        assert_eq!(asked[0]["class"], "verdict");
        assert!(
            server.requests_to(proto::RELEASE_PATH).is_empty()
                && server.requests_to(proto::REFUSE_PATH).is_empty(),
            "nothing to answer"
        );
    }
}

#[test]
#[serial]
fn a_granted_comment_goes_once_and_is_released() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), true);
    let program = gh(dir.path(), "gh", "printf '{\"html_url\":\"https://x/y\"}\\n'");
    let Ok(out) = comment(dir.path(), &program).into_result() else {
        panic!("the write goes")
    };
    assert!(out.status.success());
    assert_eq!(spawn_count(dir.path()), 1);
    let asked = server.requests_to(proto::WRITE_PERMIT_PATH);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["class"], "verdict");
    assert!(asked[0]["host_id"].as_str().is_some_and(|h| !h.is_empty()));
    let released = server.requests_to(proto::RELEASE_PATH);
    assert_eq!(released.len(), 1, "the grant is answered");
    assert_eq!(released[0]["assignment_id"], "w-7");
    assert_eq!(released[0]["outcome"], "success");
}

/// A granted write GitHub refuses as content creation reports the refusal
/// with its `Retry-After` — which arms the fleet hold — while an unrelated
/// forge failure is released and keeps its ordinary error path.
#[test]
#[serial]
fn a_content_block_on_a_granted_write_is_reported_with_its_retry_after() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), true);
    let block = concat!(
        "gh: You have exceeded a secondary rate limit and have been temporarily blocked ",
        "from content creation. Please wait a few minutes before you try again. (HTTP 403; ",
        "retry-after: 120)"
    );
    let program = gh(
        dir.path(),
        "gh",
        &format!("printf '%s\\n' '{}' >&2\nexit 1", block.replace('\'', "'\\''")),
    );
    let Ok(out) = comment(dir.path(), &program).into_result() else {
        panic!("it ran")
    };
    assert!(!out.status.success());
    let refused = server.requests_to(proto::REFUSE_PATH);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["assignment_id"], "w-7");
    assert_eq!(refused[0]["reason"], crate::writer_limit::CONTENT_BLOCK_OUTCOME);
    assert_eq!(refused[0]["retry_after_s"], 120);
    assert!(server.requests_to(proto::RELEASE_PATH).is_empty());
}

/// #18046: GraphQL's wording of the same block, as porcelain `gh pr comment`
/// reports it, answers the permit as blocked, never as landed.
#[test]
#[serial]
fn a_submitted_too_quickly_refusal_is_reported_as_blocked() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), true);
    let program = gh(
        dir.path(),
        "gh",
        "echo 'GraphQL: was submitted too quickly (addComment)' >&2; exit 1",
    );
    let Ok(out) = comment(dir.path(), &program).into_result() else {
        panic!("it ran")
    };
    assert!(!out.status.success());
    let refused = server.requests_to(proto::REFUSE_PATH);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["reason"], crate::writer_limit::CONTENT_BLOCK_OUTCOME);
    assert!(server.requests_to(proto::RELEASE_PATH).is_empty());
}

#[test]
#[serial]
fn an_unrelated_failure_releases_the_permit_and_keeps_its_error() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), true);
    let program = gh(dir.path(), "gh", "printf 'HTTP 404: Not Found\\n' >&2; exit 1");
    let Ok(out) = comment(dir.path(), &program).into_result() else {
        panic!("it ran")
    };
    assert!(!out.status.success());
    assert_eq!(server.requests_to(proto::RELEASE_PATH).len(), 1);
    assert!(server.requests_to(proto::REFUSE_PATH).is_empty());
}

/// Fleet mode off: no call, no span, the write goes as it did. A read and a
/// label edit ask nothing even in fleet mode.
#[test]
#[serial]
fn fleet_mode_off_and_non_creating_writes_ask_nothing() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), false);
    let program = gh(dir.path(), "gh", "printf created");
    assert!(comment(dir.path(), &program).into_result().is_ok());
    assert_eq!(spawn_count(dir.path()), 1);
    assert!(server.requests().is_empty(), "fleet mode is off");

    reset_for_test();
    enable(dir.path(), &server.url(), true);
    for argv in [
        vec!["pr", "view", "7", "--json", "state"],
        vec!["api", "repos/o/r/pulls/7"],
        vec!["issue", "edit", "7", "--add-label", "x"],
        vec!["api", "-X", "PATCH", "repos/o/r/issues/7", "-f", "body=y"],
    ] {
        let out = GhInvocation::new(
            Operation::new("pr_lease.comment"),
            AccessIntent::Write,
            GhTarget::None,
            TIMEOUT,
        )
        .program(&program)
        .current_dir(dir.path())
        .args(argv.iter().copied())
        .run();
        assert!(out.into_result().is_ok(), "{argv:?}");
    }
    assert!(server.requests().is_empty(), "no content is created");
}

/// An unreachable captain fails open (the documented fallback) and is
/// counted; the write goes unpaced.
#[test]
#[serial]
fn an_unreachable_captain_fails_open() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    enable(dir.path(), &TestServer::dead_url(), true);
    let program = gh(dir.path(), "gh", "printf created");
    let before = write_permit::fallbacks();
    assert!(comment(dir.path(), &program).into_result().is_ok());
    assert_eq!(spawn_count(dir.path()), 1);
    assert_eq!(write_permit::fallbacks(), before + 1);
}

/// A claim's lease comment already spent its permit on `/v1/claim`: the
/// facade asks nothing for it and marks its child, so the `gh` front does
/// not either.
#[test]
#[serial]
fn an_already_permitted_write_asks_nothing_and_marks_its_child() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), true);
    let marker = dir.path().join("marker");
    let program = crate::gh_invocation::test_support::stub(
        dir.path(),
        "gh",
        &format!(
            "printf '%s' \"${{{}}} \" \"${{{}}}\" > '{}'\nprintf created",
            write_permit::PERMITTED_ENV,
            super::BOOKED_ENV,
            marker.display()
        ),
    );
    let out = GhInvocation::new(
        Operation::new("pr_lease.comment"),
        AccessIntent::Write,
        GhTarget::None,
        TIMEOUT,
    )
    .forge_op(crate::forge_call_stats::ops::COMMENT_CREATE)
    .program(&program)
    .current_dir(dir.path())
    .write_already_permitted()
    .args([
        "api",
        "-X",
        "POST",
        "repos/o/r/issues/3/comments",
        "-f",
        "body=hi",
    ])
    .run();
    assert!(out.into_result().is_ok());
    assert!(std::fs::read_to_string(&marker).unwrap().contains("1 1"), "marked");
    assert!(server.requests().is_empty(), "one write, one permit");
}

/// The issue creation asks as a `proposal` — the class that waits first
/// under contention while verdicts and merges keep the bucket's floor.
#[test]
#[serial]
fn an_issue_creation_asks_as_a_proposal() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), true);
    let program = gh(dir.path(), "gh", "printf 'https://github.com/o/r/issues/9\\n'");
    let out = GhInvocation::new(
        Operation::new("forge.create_issue.write"),
        AccessIntent::Write,
        GhTarget::None,
        TIMEOUT,
    )
    .forge_op(crate::forge_call_stats::ops::ISSUE_CREATE)
    .program(&program)
    .current_dir(dir.path())
    .args(["issue", "create", "--title", "t", "--repo", "o/r"])
    .run();
    assert!(out.into_result().is_ok());
    let asked = server.requests_to(proto::WRITE_PERMIT_PATH);
    assert_eq!(asked[0]["class"], "proposal");
    assert_eq!(server.requests_to(proto::RELEASE_PATH).len(), 1);
}

/// The library form behind the merge-exec host: the merge's class, and the
/// settle path a `HOLD` never reaches.
#[test]
#[serial]
fn the_merge_asks_as_a_verdict() {
    reset_for_test();
    let dir = tempfile::tempdir().unwrap();
    let server = captain(granted);
    enable(dir.path(), &server.url(), true);
    let program = gh(dir.path(), "gh", "printf merged");
    let out = GhInvocation::new(
        Operation::new("pr_lease.comment"),
        AccessIntent::Write,
        GhTarget::None,
        TIMEOUT,
    )
    .program(&program)
    .current_dir(dir.path())
    .args([
        "api",
        "repos/o/r/pulls/7/merge",
        "-X",
        "PUT",
        "-f",
        "merge_method=squash",
    ])
    .run();
    assert!(out.into_result().is_ok(), "it ran");
    assert_eq!(server.requests_to(proto::WRITE_PERMIT_PATH)[0]["class"], "verdict");
}

#[test]
fn a_captured_run_settles_from_its_exit_and_stderr() {
    use crate::gh_invocation::test_support::stub;
    use crate::gh_invocation::GhCompletion;
    reset_for_test();
    for (body, expected) in [
        (
            "printf 'blocked from content creation (HTTP 403; retry-after: 30)\\n' >&2; exit 1",
            Settled::Blocked {
                retry_after_s: Some(30),
            },
        ),
        ("printf 'HTTP 404\\n' >&2; exit 1", Settled::Landed),
        ("printf ok", Settled::Landed),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let program = stub(dir.path(), "gh", body);
        let result = GhInvocation::new(
            Operation::new("pr_lease.comment"),
            AccessIntent::Write,
            GhTarget::None,
            TIMEOUT,
        )
        .program(&program)
        .current_dir(dir.path())
        .write_already_permitted()
        .args([
            "api",
            "-X",
            "POST",
            "repos/o/r/issues/3/comments",
            "-f",
            "body=hi",
        ])
        .execute();
        assert_eq!(Settled::of_run(&result), Some(expected), "{body}");
    }
    // Nothing was sent: the permit is left to lapse at the captain.
    let missing = std::path::Path::new("/nonexistent/loom-test-gh");
    let result = GhInvocation::new(
        Operation::new("pr_lease.comment"),
        AccessIntent::Write,
        GhTarget::None,
        TIMEOUT,
    )
    .program(missing)
    .execute();
    assert_eq!(Settled::of_run(&result), None);
    let _ = GhCompletion::Passthrough;
}

/// The answer's accessors.
#[test]
fn the_answer_names_its_permit_and_its_wait() {
    let permit = write_permit::Permit::new("http://c", "w-1");
    let granted = Answer::Granted {
        permit: Some(permit),
    };
    assert_eq!(granted.permit().map(|p| p.id.as_str()), Some("w-1"));
    assert_eq!(granted.wait(), None);
    let wait = Answer::Wait {
        reason: "write_queued".into(),
        retry_after_s: Some(12),
    };
    assert_eq!(wait.permit(), None);
    assert_eq!(wait.wait(), Some(("write_queued", Some(12))));
    assert_eq!(write_permit::class_of("verdict"), Some(Class::Verdict));
    let _ = Duration::from_secs(1);
}
