//! Tests for the front's spanned write passthrough (#13170).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::{gate, head_sha, operation_of, run};
use crate::gh_invocation::telemetry::set_test_ambient;
use crate::observability::ops::capture::capture;

const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(ToString::to_string).collect()
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn stub(dir: &Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("gh-stub");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn writes_map_to_a_fixed_operation_vocabulary() {
    for (argv, want) in [
        (&["pr", "create", "--title", "t"][..], Some("pr.create")),
        (&["pr", "comment", "7", "--body", "x"], Some("comment.create")),
        (&["issue", "comment", "7", "-F", "-"], Some("comment.create")),
        (&["issue", "comment", "7", "--edit-last"], Some("comment.edit")),
        (&["pr", "edit", "7", "--add-label", "a"], Some("label.add")),
        (&["issue", "edit", "7", "--remove-label=a"], Some("label.remove")),
        (
            &["pr", "edit", "7", "--add-label", "a", "--remove-label", "b"],
            Some("label.edit"),
        ),
        (&["pr", "edit", "7", "--title", "t"], Some("pr.edit")),
        (&["issue", "edit", "7", "--title", "t"], Some("issue.edit")),
        // #17574: every other content creation is spanned too.
        (&["issue", "create", "--title", "t"], Some("issue.create")),
        (&["issue", "new"], Some("issue.create")),
        (&["pr", "new"], Some("pr.create")),
        (&["pr", "review", "9", "--approve"], Some("pr.review")),
        (&["pr", "revert", "9"], Some("pr.revert")),
        (&["issue", "close", "7", "-c", "done"], Some("issue.close")),
        (&["issue", "reopen", "7", "--comment=x"], Some("issue.reopen")),
        (&["pr", "close", "9", "--comment", "x"], Some("pr.close")),
        (&["pr", "reopen", "9", "-c", "x"], Some("pr.reopen")),
        (&["-R", "o/r", "issue", "create"], Some("issue.create")),
        (&["api", "repos/o/r/issues/7/comments", "-f", "body=x"], Some("api.rest")),
        (&["api", "--method=post", "repos/o/r/pulls/9/comments"], Some("api.rest")),
        (
            &["api", "--method", "POST", "repos/o/r/pulls", "--input", "-"],
            Some("api.rest"),
        ),
        // Not spanned: writes that create nothing.
        (&["issue", "close", "7"], None),
        (&["pr", "close", "9"], None),
        (&["api", "-X", "POST", "repos/o/r/issues/7/labels"], None),
        (&["issue", "create", "--web"], None),
        // Not spanned: reads, merges (#12029), help, other commands.
        (&["pr", "view", "7"], None),
        (&["pr", "merge", "7"], None),
        (&["pr", "create", "--help"], None),
        (&["pr", "create", "--web"], None),
        (&["api", "repos/o/r/issues/7/labels"], None),
        (&["pr"], None),
    ] {
        assert_eq!(operation_of(&words(argv)), want, "{argv:?}");
    }
}

#[test]
fn head_sha_is_omitted_when_the_call_names_its_own_head() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(head_sha(&words(&["pr", "create", "--head", "x"]), Some(dir.path())), None);
    assert_eq!(head_sha(&words(&["pr", "create", "-H", "x"]), Some(dir.path())), None);
    // Not a git checkout, and no cwd: unknown, not guessed.
    assert_eq!(head_sha(&words(&["pr", "create"]), Some(dir.path())), None);
    assert_eq!(head_sha(&words(&["pr", "create"]), None), None);
}

#[test]
fn no_ambient_context_declines_so_the_caller_execs() {
    set_test_ambient(None, None);
    let dir = tempfile::tempdir().unwrap();
    let gh = stub(dir.path(), "exit 0");
    let (got, captured) = capture(|| {
        run(
            &gh,
            &os(&["pr", "edit", "7", "--add-label", "a"]),
            ("S", "1".into()),
            None,
            None,
            false,
            None,
        )
    });
    assert_eq!(got, None);
    assert!(captured.spans.is_empty());
}

#[test]
fn an_unclassified_call_declines_even_with_a_context() {
    set_test_ambient(Some(TRACEPARENT), None);
    let dir = tempfile::tempdir().unwrap();
    let gh = stub(dir.path(), "exit 0");
    let (got, captured) = capture(|| {
        run(&gh, &os(&["pr", "merge", "7"]), ("S", "1".into()), None, None, false, None)
    });
    set_test_ambient(None, None);
    assert_eq!(got, None);
    assert!(captured.spans.is_empty());
}

#[test]
fn a_traced_write_emits_one_span_and_returns_the_childs_exit_code() {
    set_test_ambient(Some(TRACEPARENT), None);
    let dir = tempfile::tempdir().unwrap();
    let gh = stub(dir.path(), "exit 3");
    let (got, captured) = capture(|| {
        run(
            &gh,
            &os(&[
                "issue",
                "edit",
                "13170",
                "--add-label",
                "loom:building",
                "-R",
                "acme/widgets",
            ]),
            ("S", "1".into()),
            None,
            Some("acme/widgets"),
            false,
            None,
        )
    });
    set_test_ambient(None, None);
    assert_eq!(got, Some(3));
    assert_eq!(captured.spans.len(), 1);
    let span = &captured.spans[0];
    let attr = |k: &str| span.attributes.get(k).map(String::as_str);
    assert_eq!(attr("github.operation"), Some("label.add"));
    assert_eq!(attr("github.repo"), Some("acme/widgets"));
    assert_eq!(attr("github.number"), Some("13170"));
    assert_eq!(attr("github.outcome"), Some("exit_nonzero"));
    assert_eq!(attr("github.exit_code"), Some("3"));
    assert_eq!(attr("github.access_intent"), Some("write"));
    assert_eq!(attr("loom.head_sha"), None, "only pr.create carries a head");
    assert_eq!(span.parent_span_id.as_ref().map(|s| s.as_str()), Some("b7ad6b7169203331"));
}

#[test]
fn a_successful_write_is_an_ok_span_with_exit_zero() {
    set_test_ambient(Some(TRACEPARENT), None);
    let dir = tempfile::tempdir().unwrap();
    let gh = stub(dir.path(), "exit 0");
    let (got, captured) = capture(|| {
        run(
            &gh,
            &os(&["pr", "comment", "9", "--body", "x"]),
            ("S", "1".into()),
            None,
            None,
            false,
            None,
        )
    });
    set_test_ambient(None, None);
    assert_eq!(got, Some(0));
    let span = &captured.spans[0];
    assert_eq!(span.attributes["github.operation"], "comment.create");
    assert_eq!(span.attributes["github.outcome"], "ok");
    assert_eq!(span.attributes["github.number"], "9");
}

#[test]
fn the_child_gets_the_argv_and_sentinel_unchanged_and_streams_pass_through() {
    set_test_ambient(Some(TRACEPARENT), None);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("argv");
    let gh = stub(
        dir.path(),
        &format!(
            "printf '%s|' \"$@\" > {}; printf '%s' \"$S\" >> {}",
            out.display(),
            out.display()
        ),
    );
    let argv = ["pr", "comment", "9", "--body", "two words"];
    let (got, _) = capture(|| run(&gh, &os(&argv), ("S", "1".into()), None, None, false, None));
    set_test_ambient(None, None);
    assert_eq!(got, Some(0));
    assert_eq!(std::fs::read_to_string(out).unwrap(), "pr|comment|9|--body|two words|1");
}

#[test]
fn a_spawn_failure_is_a_span_and_exit_127() {
    set_test_ambient(Some(TRACEPARENT), None);
    let missing = Path::new("/nonexistent/loom-test-gh");
    let (got, captured) = capture(|| {
        run(
            missing,
            &os(&["pr", "comment", "9", "--body", "x"]),
            ("S", "1".into()),
            None,
            None,
            false,
            None,
        )
    });
    set_test_ambient(None, None);
    assert_eq!(got, Some(127));
    assert_eq!(captured.spans[0].attributes["github.outcome"], "spawn_failed");
}

#[test]
fn a_pr_create_span_carries_the_checkouts_head_and_drops_a_non_sha() {
    use crate::gh_invocation::telemetry::InvocationSpan;
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| crate::test_git_helpers::run(repo.path(), args);
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "x"]);
    let head = git(&["rev-parse", "HEAD"]);
    assert_eq!(
        head_sha(&words(&["pr", "create"]), Some(repo.path())).as_deref(),
        Some(head.as_str())
    );

    set_test_ambient(Some(TRACEPARENT), None);
    let dir = tempfile::tempdir().unwrap();
    let gh = stub(dir.path(), "exit 0");
    let (got, captured) = capture(|| {
        run(
            &gh,
            &os(&["pr", "create", "--title", "t"]),
            ("S", "1".into()),
            Some(repo.path()),
            None,
            false,
            None,
        )
    });
    set_test_ambient(None, None);
    assert_eq!(got, Some(0));
    assert_eq!(captured.spans[0].attributes["github.operation"], "pr.create");
    assert_eq!(captured.spans[0].attributes["loom.head_sha"], head);

    let inv = crate::gh_invocation::GhInvocation::new(
        crate::gh_invocation::Operation::new("pr.create"),
        crate::gh_invocation::AccessIntent::Write,
        crate::gh_invocation::GhTarget::None,
        std::time::Duration::from_secs(1),
    )
    .parent(crate::gh_invocation::ParentContext::Missing);
    for bad in ["", "HEAD", "abc", &"z".repeat(40)] {
        let open = InvocationSpan::open(&inv).with_head_sha(Some(bad));
        let rec = open.record(
            &inv,
            crate::gh_invocation::GhBinSource::Path,
            crate::gh_invocation::telemetry::Outcome::Ok,
            Some(0),
            chrono::Utc::now(),
            &crate::gh_invocation::billing::Billing::not_sent(
                "other",
                &crate::gh_invocation::accounting::cred_of_with(None, false),
                "writer",
            ),
        );
        assert!(!rec.attributes.contains_key("loom.head_sha"), "{bad:?}");
    }
}

/// #17574: one comment is one `content_creating` span, whether or not the
/// agent `gh` front sits between a facade invocation and `gh`. The facade's
/// own child environment (its traceparent and `LOOM_GH_BOOKED`) is handed to
/// the front exactly as a real nested run would: the front's span is then a
/// child of the facade's and leaves the creation to it. An agent's own `gh`
/// call (no facade caller) is still counted by the front.
#[test]
fn one_comment_is_one_content_creating_span_with_or_without_the_front() {
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation, ParentContext};
    let argv = ["issue", "comment", "7", "--body", "example"];
    let creations = |spans: &[crate::telemetry::trace::SpanRecord]| {
        spans
            .iter()
            .filter(|s| {
                s.attributes.get("github.write_class").map(String::as_str)
                    == Some("content_creating")
            })
            .count()
    };
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let real_calls = dir.path().join("real-calls");
    let env_seen = dir.path().join("env");
    // The facade's `gh`: a stub that records the environment its child
    // inherits and counts its runs — GitHub's call with the front absent, the
    // front's run with it present.
    let facade_gh = stub(
        dir.path(),
        &format!(
            "printf '%s %s\\n' \"$LOOM_GH_BOOKED\" \"$LOOM_TRACEPARENT\" > '{}'\necho call >> '{}'",
            env_seen.display(),
            calls.display()
        ),
    );
    let outer = || {
        GhInvocation::new(
            Operation::new("forge.passthrough"),
            AccessIntent::Write,
            GhTarget::None,
            std::time::Duration::from_secs(10),
        )
        .parent(ParentContext::Missing)
        .program(&facade_gh)
        .args(argv)
    };

    // Front absent: the facade's span is the only one, and it counts.
    let (_, captured) = capture(|| outer().run());
    assert_eq!(captured.spans.len(), 1);
    assert_eq!(creations(&captured.spans), 1, "front absent");
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);

    // Front present: the facade spawns the front, which spans the same call.
    let (_, outer_spans) = capture(|| outer().run());
    let seen = std::fs::read_to_string(&env_seen).unwrap();
    let (booked, traceparent) = seen.trim().split_once(' ').unwrap();
    assert_eq!(booked, "1", "the facade marks its child as booked");
    set_test_ambient(Some(traceparent), None);
    let real_gh_dir = tempfile::tempdir().unwrap();
    let real_gh = stub(real_gh_dir.path(), &format!("echo call >> '{}'", real_calls.display()));
    let (code, inner_spans) =
        capture(|| run(&real_gh, &os(&argv), ("S", "1".into()), None, None, booked == "1", None));
    set_test_ambient(None, None);
    assert_eq!(code, Some(0));
    assert_eq!(inner_spans.spans.len(), 1);
    let inner = &inner_spans.spans[0];
    assert_eq!(
        inner.parent_span_id.as_ref(),
        Some(&outer_spans.spans[0].context.span_id),
        "the front's span nests under the facade's"
    );
    assert_eq!(inner.attributes["github.operation"], "comment.create");
    assert_eq!(inner.attributes["github.write_class"], "other_write");
    let all: Vec<_> = outer_spans
        .spans
        .iter()
        .chain(&inner_spans.spans)
        .cloned()
        .collect();
    assert_eq!(creations(&all), 1, "front present");
    assert_eq!(
        std::fs::read_to_string(&real_calls)
            .unwrap()
            .lines()
            .count(),
        1,
        "one GitHub call"
    );

    // An agent's own `gh issue comment` reaches the front with no facade
    // caller: the front's span is the only one, and it counts.
    set_test_ambient(Some(TRACEPARENT), None);
    let (_, direct) =
        capture(|| run(&real_gh, &os(&argv), ("S", "1".into()), None, None, false, None));
    set_test_ambient(None, None);
    assert_eq!(direct.spans.len(), 1);
    assert_eq!(creations(&direct.spans), 1, "agent's own call");
}

/// #17578: the front asks the captain for a write it sends itself.
mod write_permit {
    use super::*;
    use crate::env_test_support::EnvGuard;
    use crate::fleet_dispatch::proto;
    use crate::fleet_dispatch::test_server::TestServer;
    use crate::fleet_dispatch::worker::reset_for_test;
    use crate::fleet_dispatch::write_permit::{self, Answer};
    use serde_json::json;
    use serial_test::serial;

    fn fleet_at(dir: &Path, url: &str) -> EnvGuard {
        write_permit::enable_for_test();
        crate::sweep_registry::test_support::write_config(
            dir,
            &json!({"fleetDispatch": {"enabled": true, "url": url}}).to_string(),
        );
        EnvGuard::set("LOOM_WORKSPACE_ROOT", dir)
    }

    fn fleet(dir: &Path, server: &TestServer) -> EnvGuard {
        fleet_at(dir, &server.url())
    }

    fn granting() -> TestServer {
        TestServer::start(move |path, _| match path {
            proto::WRITE_PERMIT_PATH => {
                (200, json!({"server_epoch":"e1","granted":true,"permit_id":"w-1"}))
            }
            _ => (200, json!({"server_epoch":"e1","known":false})),
        })
    }

    const BLOCK: &str = "gh: You have exceeded a secondary rate limit and have been temporarily blocked from content creation. Please wait a few minutes before you try again. (HTTP 403; retry-after: 45)";

    /// Nothing is asked for a read or a label edit, for a child the daemon
    /// facade booked (it asked), for a child whose parent holds the permit,
    /// or with fleet mode off.
    #[test]
    #[serial]
    fn nothing_is_asked_unless_the_front_sends_content_it_owns() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let server = granting();
        {
            let off = tempfile::tempdir().unwrap();
            let _off = fleet_at(off.path(), "http://captain.invalid");
            crate::sweep_registry::test_support::write_config(
                off.path(),
                &json!({"fleetDispatch": {"enabled": false, "url": "http://captain.invalid"}})
                    .to_string(),
            );
            assert!(gate(&words(&["pr", "create"]), false).is_none(), "fleet mode off");
        }
        let _fleet = fleet(dir.path(), &server);
        assert!(gate(&words(&["pr", "view", "7"]), false).is_none());
        assert!(gate(&words(&["issue", "edit", "7", "--add-label", "x"]), false).is_none());
        assert!(gate(&words(&["pr", "merge", "7"]), true).is_none(), "booked: the facade asked");
        assert!(server.requests().is_empty());
        let _permitted = EnvGuard::set(write_permit::PERMITTED_ENV, "1");
        assert!(gate(&words(&["pr", "create"]), false).is_none(), "the parent asked");
        assert!(server.requests().is_empty());
    }

    /// The supported direct paths and their classes: PR creation, a
    /// verdict or role comment, a review and a review comment are verdicts;
    /// an Architect, Hermit or Guide proposal is a proposal.
    #[test]
    #[serial]
    fn every_direct_content_write_asks_in_its_class() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let server = granting();
        let _fleet = fleet(dir.path(), &server);
        for (argv, class) in [
            (&["pr", "create", "--title", "t"][..], "verdict"),
            (&["pr", "comment", "7", "--body", "x"], "verdict"),
            (&["issue", "comment", "7", "--body", "x"], "verdict"),
            (&["pr", "review", "7", "--approve"], "verdict"),
            (&["api", "-X", "POST", "repos/o/r/pulls/7/comments"], "verdict"),
            (&["api", "--method", "POST", "repos/o/r/pulls", "--input", "-"], "verdict"),
            (&["issue", "create", "--title", "t"], "proposal"),
            (
                &[
                    "api",
                    "--method",
                    "POST",
                    "repos/o/r/issues",
                    "--input",
                    "-",
                ],
                "proposal",
            ),
        ] {
            assert!(matches!(gate(&words(argv), false), Some(Answer::Granted { .. })), "{argv:?}");
            let asked = server.requests_to(proto::WRITE_PERMIT_PATH);
            assert_eq!(asked.last().unwrap()["class"], class, "{argv:?}");
        }
    }

    /// A granted write the front sends itself runs as a child — with no
    /// ambient trace context, which otherwise leaves it to the exec — and
    /// its permit is released when it lands.
    #[test]
    #[serial]
    fn a_granted_write_runs_as_a_child_and_is_released() {
        reset_for_test();
        set_test_ambient(None, None);
        let dir = tempfile::tempdir().unwrap();
        let server = granting();
        let _fleet = fleet(dir.path(), &server);
        let answer = gate(&words(&["pr", "create", "--title", "t"]), false).unwrap();
        let gh = stub(dir.path(), "printf created");
        let (code, captured) = capture(|| {
            run(
                &gh,
                &os(&["pr", "create", "--title", "t"]),
                ("S", "1".into()),
                None,
                None,
                false,
                Some(&answer),
            )
        });
        assert_eq!(code, Some(0));
        assert!(
            captured
                .spans
                .iter()
                .any(|s| format!("{:?}", s.name).contains("invoke github")),
            "one span, as for a traced write: {:?}",
            captured
                .spans
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
        );
        let released = server.requests_to(proto::RELEASE_PATH);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0]["assignment_id"], "w-1");
        assert!(server.requests_to(proto::REFUSE_PATH).is_empty());
    }

    /// GitHub's content-creation block on a granted write is reported with
    /// its `Retry-After`, so the fleet hold arms; gh's own words still reach
    /// the agent's stderr.
    #[test]
    #[serial]
    fn a_content_block_on_the_fronts_write_is_reported_with_its_retry_after() {
        reset_for_test();
        set_test_ambient(None, None);
        let dir = tempfile::tempdir().unwrap();
        let server = granting();
        let _fleet = fleet(dir.path(), &server);
        let answer = gate(&words(&["pr", "comment", "7", "--body", "x"]), false).unwrap();
        let gh = stub(dir.path(), &format!("printf '%s\\n' '{BLOCK}' >&2\nexit 1"));
        let (code, _) = capture(|| {
            run(
                &gh,
                &os(&["pr", "comment", "7", "--body", "x"]),
                ("S", "1".into()),
                None,
                None,
                false,
                Some(&answer),
            )
        });
        assert_eq!(code, Some(1), "gh's exit status is the agent's");
        let refused = server.requests_to(proto::REFUSE_PATH);
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0]["assignment_id"], "w-1");
        assert_eq!(refused[0]["reason"], crate::writer_limit::CONTENT_BLOCK_OUTCOME);
        assert_eq!(refused[0]["retry_after_s"], 45);
        assert!(server.requests_to(proto::RELEASE_PATH).is_empty());
    }

    /// An unreachable captain fails open: the front asks nothing more and
    /// the write goes unpaced.
    #[test]
    #[serial]
    fn an_unreachable_captain_lets_the_front_write_unpaced() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let _fleet = fleet_at(dir.path(), &TestServer::dead_url());
        let before = write_permit::fallbacks();
        let answer = gate(&words(&["pr", "create"]), false).unwrap();
        assert!(matches!(answer, Answer::FailOpen { .. }));
        assert!(answer.may_write());
        assert_eq!(write_permit::fallbacks(), before + 1);
        set_test_ambient(None, None);
        let gh = stub(dir.path(), "printf created");
        let (code, captured) = capture(|| {
            run(&gh, &os(&["pr", "create"]), ("S", "1".into()), None, None, false, Some(&answer))
        });
        assert_eq!(code, None, "no permit to answer: the caller execs, as before");
        assert!(captured.spans.is_empty());
    }
}
