#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::gh_invocation::{
    AccessIntent, GhBinSource, GhCompletion, GhInvocation, GhTarget, Operation, ParentContext,
};
use crate::observability::ops::capture::{capture, without_global_sink};
use crate::telemetry::trace::journal::Journal;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

fn op(target: GhTarget, timeout: Duration) -> GhInvocation {
    GhInvocation::new(Operation::new("issue.list"), AccessIntent::Read, target, timeout)
        .parent(ParentContext::Missing)
}

fn read_op() -> GhInvocation {
    op(GhTarget::repo("acme/widgets").unwrap(), Duration::from_secs(10))
}

/// A stub `gh` running `body`, which may print `$TRACEPARENT`.
fn stub(dir: &Path, body: &str) -> String {
    let path = dir.join("gh-stub");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

/// Execute `inv` against `body` with the ops path captured and the failure
/// sink pointed at a fresh dir: `(completion, spans, failure records)`.
fn run(
    inv: GhInvocation,
    body: &str,
) -> (
    Result<GhCompletion, crate::proc_exec::ExecError>,
    Vec<SpanRecord>,
    Vec<FailureRecord>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let records = tmp.path().join("records");
    set_test_record_dir(Some(records.clone()));
    let program = stub(tmp.path(), body);
    let (result, captured) = capture(|| inv.execute_with(&program, GhBinSource::EnvOverride));
    set_test_record_dir(None);
    (result, captured.spans, read_records(&records))
}

fn attr<'a>(span: &'a SpanRecord, key: &str) -> Option<&'a str> {
    span.attributes.get(key).map(String::as_str)
}

fn stdout_of(result: Result<GhCompletion, crate::proc_exec::ExecError>) -> String {
    match result.unwrap() {
        GhCompletion::Captured(Completion::Exited(out)) => {
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
        other => panic!("expected a captured exit, got {other:?}"),
    }
}

#[test]
fn outcome_vocabulary_is_closed_and_matches_serde() {
    let names: BTreeSet<_> = Outcome::ALL.iter().map(|o| o.as_str()).collect();
    assert_eq!(names.len(), Outcome::ALL.len(), "duplicate outcome name");
    for outcome in Outcome::ALL {
        let json = serde_json::to_string(&outcome).unwrap();
        assert_eq!(json, format!("\"{}\"", outcome.as_str()));
    }
}

#[test]
fn a_successful_invocation_emits_one_ok_span_and_no_failure_record() {
    let (result, spans, records) = run(read_op(), "echo ok");
    assert!(matches!(
        result,
        Ok(GhCompletion::Captured(ref c)) if c.succeeded()
    ));
    assert_eq!(spans.len(), 1, "exactly one invoke github span");
    let span = &spans[0];
    assert_eq!(span.name, SpanName::GithubInvoke);
    assert_eq!(span.name.as_str(), "invoke github");
    assert_eq!(span.status, SpanStatus::Ok);
    assert_eq!(attr(span, "github.operation"), Some("issue.list"));
    assert_eq!(attr(span, "github.access_intent"), Some("read"));
    assert_eq!(attr(span, "github.target"), Some("acme/widgets"));
    assert_eq!(attr(span, "github.outcome"), Some("ok"));
    assert_eq!(attr(span, "github.exit_code"), Some("0"));
    assert_eq!(attr(span, "github.launcher"), Some("env_override"));
    assert!(attr(span, "loom.daemon.revision").is_some(), "provenance stamped");
    assert!(span.ended_at >= span.started_at);
    assert!(records.is_empty(), "{records:?}");
}

#[test]
fn a_parentless_invocation_is_its_own_root_and_records_context_source_missing() {
    let (result, spans, _) = run(read_op(), "echo \"tp=${TRACEPARENT:-unset}\"");
    let span = &spans[0];
    assert_eq!(attr(span, "context_source"), Some("missing"));
    assert_eq!(span.parent_span_id, None);
    // The span is exported, so the child is handed the span's own context.
    assert!(stdout_of(result).contains(&format!("tp={}", span.context.traceparent())));
}

#[test]
fn a_parented_invocation_is_a_child_of_the_callers_span() {
    let parent = TraceContext::derived("sweep", &["acme/widgets", "sweep-issue-1-1"]);
    let inv = read_op().parent(ParentContext::Parent(parent.clone()));
    let (result, spans, _) = run(inv, "echo \"tp=${TRACEPARENT:-unset}\"");
    let span = &spans[0];
    assert_eq!(attr(span, "context_source"), Some("parent"));
    assert_eq!(span.context.trace_id, parent.trace_id, "joins the sweep's trace");
    assert_eq!(span.parent_span_id.as_ref(), Some(&parent.span_id));
    assert_ne!(span.context.span_id, parent.span_id);
    assert!(stdout_of(result).contains(&format!("tp={}", span.context.traceparent())));
}

#[test]
fn without_an_exporter_the_child_gets_the_callers_context_not_a_phantom_span() {
    let parent = TraceContext::derived("sweep", &["acme/widgets", "sweep-issue-2-1"]);
    let inv = read_op().parent(ParentContext::Parent(parent.clone()));
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(tmp.path(), "echo \"tp=${TRACEPARENT:-unset}\"");
    // No capture, no global sink, no ambient journal: nothing is exported.
    let out = stdout_of(inv.execute_with(&program, GhBinSource::EnvOverride));
    assert!(out.contains(&format!("tp={}", parent.traceparent())), "{out}");
}

#[test]
fn span_ids_are_deterministic_and_distinct_per_invocation() {
    let parent = TraceContext::derived("sweep", &["acme/widgets", "sweep-issue-3-1"]);
    let inv = read_op().parent(ParentContext::Parent(parent));
    let at = Utc::now();
    let a = InvocationSpan::open_at(&inv, at, "100.1".into());
    let again = InvocationSpan::open_at(&inv, at, "100.1".into());
    let b = InvocationSpan::open_at(&inv, at, "100.2".into());
    assert_eq!(a.context, again.context, "same facts, same IDs");
    assert_ne!(a.context.span_id, b.context.span_id, "same instant, distinct spans");

    let root = read_op();
    let r1 = InvocationSpan::open_at(&root, at, "100.1".into());
    let r2 = InvocationSpan::open_at(&root, at, "100.2".into());
    assert_ne!(r1.context.trace_id, r2.context.trace_id, "ad-hoc roots never share a trace");
    assert_eq!(r1.context, InvocationSpan::open_at(&root, at, "100.1".into()).context);
}

#[test]
fn concurrent_invocations_never_share_a_span() {
    let inv = read_op();
    let spans: Vec<_> = (0..16).map(|_| InvocationSpan::open(&inv)).collect();
    let ids: BTreeSet<_> = spans
        .iter()
        .map(|s| s.context.span_id.as_str().to_string())
        .collect();
    assert_eq!(ids.len(), spans.len());
}

#[test]
fn a_non_zero_exit_leaves_a_local_completion_record() {
    let (result, spans, records) = run(read_op(), "echo nope >&2; exit 7");
    assert!(result.is_ok(), "a non-zero exit is reported, not turned into an error");
    assert_eq!(attr(&spans[0], "github.outcome"), Some("exit_nonzero"));
    assert_eq!(attr(&spans[0], "github.exit_code"), Some("7"));
    assert_eq!(spans[0].status, SpanStatus::Error);
    assert_eq!(records.len(), 1, "{records:?}");
    let r = &records[0];
    assert_eq!(r.outcome, Outcome::ExitNonzero);
    assert_eq!(r.exit_code, Some(7));
    assert_eq!(r.operation, "issue.list");
    assert_eq!(r.access_intent, "read");
    assert_eq!(r.target, "acme/widgets");
    assert_eq!(r.context_source, "missing");
    assert_eq!(r.span_id, spans[0].context.span_id.as_str());
}

#[test]
fn a_launcher_routing_refusal_is_its_own_outcome() {
    let body = format!("echo 'gh-exec: {ROUTING_REFUSAL_MARKER}: api.github.com' >&2; exit 1");
    let (_, spans, records) = run(read_op(), &body);
    assert_eq!(attr(&spans[0], "github.outcome"), Some("routing_refused"));
    assert_eq!(records[0].outcome, Outcome::RoutingRefused);
}

#[test]
fn a_timeout_leaves_a_local_completion_record() {
    let inv = op(GhTarget::None, Duration::from_millis(300));
    let (result, spans, records) = run(inv, "sleep 5");
    assert!(matches!(result, Ok(GhCompletion::Captured(Completion::TimedOut { .. }))));
    assert_eq!(attr(&spans[0], "github.outcome"), Some("timeout"));
    assert_eq!(attr(&spans[0], "github.exit_code"), None);
    assert_eq!(attr(&spans[0], "github.target"), Some("none"));
    assert_eq!(records[0].outcome, Outcome::Timeout);
}

#[test]
fn a_spawn_failure_leaves_a_local_completion_record() {
    let tmp = tempfile::tempdir().unwrap();
    let records_dir = tmp.path().join("records");
    set_test_record_dir(Some(records_dir.clone()));
    let missing = tmp.path().join("no-such-gh");
    let (result, captured) =
        capture(|| read_op().execute_with(&missing.to_string_lossy(), GhBinSource::Path));
    set_test_record_dir(None);
    assert!(matches!(result, Err(crate::proc_exec::ExecError::Spawn(_))));
    assert_eq!(captured.spans.len(), 1);
    assert_eq!(attr(&captured.spans[0], "github.outcome"), Some("spawn_failed"));
    assert_eq!(attr(&captured.spans[0], "github.launcher"), Some("path"));
    assert_eq!(read_records(&records_dir)[0].outcome, Outcome::SpawnFailed);
}

#[test]
fn failure_records_keep_their_hour_file_name_mode_and_retention() {
    let tmp = tempfile::tempdir().unwrap();
    let records_dir = tmp.path().to_path_buf();
    std::fs::set_permissions(&records_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let hour = Utc::now().timestamp().div_euclid(3600);
    let file = |h: i64| records_dir.join(format!("failures-{h}.jsonl"));
    let calls_file = records_dir.join(format!("calls-{}.jsonl", hour - RETAIN_HOURS - 2));
    std::fs::write(file(hour - RETAIN_HOURS - 1), "x\n").unwrap();
    std::fs::write(file(hour - RETAIN_HOURS), "kept\n").unwrap();
    std::fs::write(&calls_file, "kept\n").unwrap();
    let record = FailureRecord {
        t: hour * 3600,
        operation: "issue.list".to_string(),
        access_intent: "read".to_string(),
        target: "acme/widgets".to_string(),
        outcome: Outcome::ExitNonzero,
        exit_code: Some(7),
        duration_ms: 7,
        context_source: "missing".to_string(),
        trace_id: "trace".to_string(),
        span_id: "span".to_string(),
    };

    set_test_record_dir(Some(records_dir.clone()));
    record_failure(&record);
    set_test_record_dir(None);

    assert_eq!(
        read_records(&records_dir),
        vec![record],
        "the record round-trips through its own hour file"
    );
    let mode = std::fs::metadata(file(hour)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "a fresh hour file is owner-only");
    assert!(
        !file(hour - RETAIN_HOURS - 1).exists(),
        "a fresh hour file prunes those past the retention window"
    );
    assert!(file(hour - RETAIN_HOURS).exists(), "the window's edge hour is kept");
    assert!(calls_file.exists(), "another sink's files are not pruned");
}

#[test]
fn passthrough_runs_are_recorded_without_reading_their_output() {
    let inv = read_op().passthrough();
    let (result, spans, records) = run(inv, "exit 3");
    assert!(matches!(result, Ok(GhCompletion::Passthrough(_))));
    assert_eq!(attr(&spans[0], "github.outcome"), Some("exit_nonzero"));
    assert_eq!(records[0].exit_code, Some(3));
}

#[test]
fn a_sweep_child_journals_its_span_into_the_ambient_execution_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let sweep = TraceContext::derived("sweep", &["acme/widgets", "sweep-issue-4-1"]);
    let context_file = tmp
        .path()
        .join("trace-context")
        .join("sweep-issue-4-1.json");
    set_test_ambient(Some(&sweep.traceparent()), Some(context_file.clone()));
    // The default parent is the ambient one.
    let inv = GhInvocation::new(
        Operation::new("pr.view"),
        AccessIntent::Read,
        GhTarget::None,
        Duration::from_secs(10),
    );
    assert_eq!(inv.context_source(), "parent");
    let program = stub(tmp.path(), "echo \"tp=${TRACEPARENT:-unset}\"");
    let out = stdout_of(inv.execute_with(&program, GhBinSource::EnvOverride));
    set_test_ambient(None, None);

    let spans = Journal::for_context(&context_file).completed().unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, SpanName::GithubInvoke);
    assert_eq!(spans[0].context.trace_id, sweep.trace_id);
    assert_eq!(spans[0].parent_span_id.as_ref(), Some(&sweep.span_id));
    assert!(out.contains(&format!("tp={}", spans[0].context.traceparent())), "{out}");
}

#[test]
fn ambient_parsing_rejects_garbage_and_never_reads_third_party_traceparent() {
    assert_eq!(parse_ambient(Some("not-a-traceparent"), None), (None, None));
    assert_eq!(parse_ambient(None, Some(PathBuf::new())), (None, None));
    let ctx = TraceContext::derived("sweep", &["x"]);
    assert_eq!(parse_ambient(Some(&ctx.traceparent()), None).0, Some(ctx));
}

#[test]
fn every_span_attribute_survives_export_bounding() {
    // A write, so the #10752 keys (`github.number`, `github.repo`) are set too.
    let inv = GhInvocation::new(
        Operation::new("api.rest"),
        AccessIntent::Write,
        GhTarget::repo("acme/widgets").unwrap(),
        Duration::from_secs(10),
    )
    .parent(ParentContext::Missing)
    .args([
        "api",
        "-X",
        "DELETE",
        "repos/acme/widgets/issues/42/labels/loom%3Ablocked",
    ]);
    let billing = super::super::billing::Billing::not_sent(
        "graphql",
        &super::super::accounting::cred_of_with(None, false),
        "writer",
    )
    .with_repo(Some("acme/widgets"));
    let span = InvocationSpan::open(&inv).record(
        &inv,
        GhBinSource::EnvOverride,
        Outcome::ExitNonzero,
        Some(4),
        Utc::now(),
        &billing,
    );
    let bounded = span.clone().bounded();
    for key in SPAN_ATTRIBUTE_KEYS {
        assert_eq!(bounded.attributes.get(*key), span.attributes.get(*key), "{key}");
        if OPTIONAL_SPAN_ATTRIBUTE_KEYS.contains(key) {
            continue;
        }
        assert!(span.attributes.contains_key(*key), "record() never sets {key}");
    }
}

#[test]
fn spans_carry_github_api_kind() {
    let rest = read_op().args(["api", "repos/acme/widgets/issues"]);
    let gql = read_op().args(["api", "graphql", "-f", "query=x"]);
    let porcelain = read_op().args(["pr", "list"]);
    let run_list = read_op().args(["run", "list"]);
    // #10344 review: REST porcelain that was mislabelled `graphql`.
    let latest_release = read_op().args(["release", "view", "--json", "tagName"]);
    let search = read_op().args(["search", "prs", "is:open"]);
    let tagged_release = read_op().args(["release", "view", "v1.0.0"]);
    for (inv, want) in [
        (rest, "rest"),
        (gql, "graphql"),
        (porcelain, "graphql"),
        (run_list, "rest"),
        (latest_release, "rest"),
        (search, "rest"),
        (tagged_release, "mixed"),
    ] {
        let (_, spans, _) = run(inv, "echo ok");
        assert_eq!(attr(&spans[0], "github.api"), Some(want));
    }
}

/// #10343: every span carries the nine billing keys; a `--include` 304 (gh
/// exits non-zero on it) is billed `not_modified`; `github.exit_code` keeps
/// the process truth while `github.outcome` is `not_modified` (#10755).
#[test]
fn a_304_span_is_billed_not_modified_with_process_truth_unchanged() {
    let inv = read_op().args(["api", "--include", "repos/acme/widgets/issues"]);
    let body =
        "printf 'HTTP/2.0 304 Not Modified\\r\\nX-Ratelimit-Resource: core\\r\\n\\r\\n'; exit 1";
    let (_, spans, _) = run(inv, body);
    let span = &spans[0];
    assert_eq!(attr(span, "github.outcome"), Some("not_modified"));
    assert_eq!(attr(span, "github.exit_code"), Some("1"));
    assert_eq!(attr(span, "github.billing"), Some("not_modified"));
    assert_eq!(attr(span, "github.http.status"), Some("304"));
    assert_eq!(attr(span, "github.http.not_modified"), Some("true"));
    assert_eq!(attr(span, "github.http.source"), Some("headers"));
    assert_eq!(attr(span, "github.http.requests"), Some("1"));
    assert_eq!(attr(span, "github.resource"), Some("core"));
    for key in [
        "github.http.status",
        "github.http.not_modified",
        "github.http.requests",
        "github.http.source",
        "github.billing",
        "github.resource",
        "github.account",
        "github.cred_owner",
        "github.role",
    ] {
        assert!(SPAN_ATTRIBUTE_KEYS.contains(&key), "{key} not allowlisted");
        assert!(span.attributes.contains_key(key), "span lacks {key}");
    }
}

#[test]
fn a_span_without_http_evidence_records_unknown_never_a_guess() {
    let (_, spans, _) = run(read_op().args(["issue", "list"]), "echo boom >&2; exit 1");
    let span = &spans[0];
    assert_eq!(attr(span, "github.http.status"), Some("unknown"));
    assert_eq!(attr(span, "github.http.not_modified"), Some("unknown"));
    assert_eq!(attr(span, "github.http.requests"), Some("unknown"));
    assert_eq!(attr(span, "github.http.source"), Some("none"));
    assert_eq!(attr(span, "github.billing"), Some("error"));
    assert_eq!(attr(span, "github.resource"), Some("graphql"));

    let (_, spans, _) = run(
        read_op().args(["pr", "view", "9"]),
        "echo 'gh: Not Found (HTTP 404)' >&2; exit 1",
    );
    assert_eq!(attr(&spans[0], "github.http.status"), Some("404"));
    assert_eq!(attr(&spans[0], "github.http.source"), Some("stderr"));
    assert_eq!(attr(&spans[0], "github.http.not_modified"), Some("false"));
}

#[test]
fn a_spawn_failure_span_is_billed_not_sent_with_zero_requests() {
    let inv = read_op().args(["api", "repos/acme/widgets"]);
    let (result, captured) =
        capture(|| inv.execute_with("/nonexistent/gh-10343", GhBinSource::EnvOverride));
    assert!(result.is_err());
    let span = &captured.spans[0];
    assert_eq!(attr(span, "github.outcome"), Some("spawn_failed"));
    assert_eq!(attr(span, "github.billing"), Some("not_sent"));
    assert_eq!(attr(span, "github.http.requests"), Some("0"));
    assert_eq!(attr(span, "github.http.status"), Some("unknown"));
}

/// #11407: the endpoint is a template from a finite table; the raw path,
/// its owner, repo, number and query never reach the span.
#[test]
fn spans_name_the_endpoint_as_a_template_never_the_raw_path() {
    let inv = read_op().args([
        "api",
        "--include",
        "repos/acme/widgets/pulls/4242/reviews?per_page=100",
    ]);
    let (_, spans, _) = run(inv, "echo ok");
    let span = &spans[0];
    assert_eq!(attr(span, "github.route"), Some("/repos/{owner}/{repo}/pulls/{n}/reviews"));
    assert_eq!(attr(span, "http.request.method"), Some("GET"));
    assert_eq!(attr(span, "github.command"), Some("api"));
    for key in ["github.route", "github.command", "http.request.method"] {
        let value = attr(span, key).unwrap();
        for raw in ["acme", "widgets", "4242", "per_page"] {
            assert!(!value.contains(raw), "{key}={value} carries {raw}");
        }
    }

    let (_, spans, _) = run(read_op().args(["pr", "list", "--json", "number"]), "echo ok");
    assert_eq!(attr(&spans[0], "github.route"), Some("(porcelain)"));
    assert_eq!(attr(&spans[0], "github.command"), Some("pr list"));
    assert_eq!(attr(&spans[0], "http.request.method"), None);
}

/// #11407: in the agent `gh` front, the facade's `gh api` read is booked to
/// the agent's own command, so `pr view --json statusCheckRollup` polling
/// (#10629) is measurable by command and route.
#[test]
fn a_front_read_carries_the_agents_command_and_its_own_route() {
    super::super::route::set_front_command(
        &["pr", "view", "9", "--json", "statusCheckRollup"].map(String::from),
    );
    let inv = read_op().args(["api", "--include", "repos/acme/widgets/pulls/9"]);
    let (_, spans, _) = run(inv, "echo ok");
    super::super::route::clear_test_front_command();
    assert_eq!(attr(&spans[0], "github.command"), Some("pr view"));
    assert_eq!(attr(&spans[0], "github.route"), Some("/repos/{owner}/{repo}/pulls/{n}"));
    assert_eq!(attr(&spans[0], "http.request.method"), Some("GET"));
    assert_eq!(attr(&spans[0], "github.write_class"), Some("read"));
}

/// #17574: `github.write_class` says what a call does to GitHub's content.
/// One representative per class, through the facade: a comment, an issue, a
/// PR or a review creates content; every other write is `other_write`; a
/// read is `read`.
#[test]
fn write_class_separates_content_creating_writes_other_writes_and_reads() {
    let inv = |intent: AccessIntent, args: &[&str]| {
        GhInvocation::new(
            Operation::new("api.rest"),
            intent,
            GhTarget::repo("acme/widgets").unwrap(),
            Duration::from_secs(10),
        )
        .parent(ParentContext::Missing)
        .args(args)
    };
    for (intent, args, want) in [
        (
            AccessIntent::Write,
            &["issue", "comment", "7", "--body", "x"][..],
            "content_creating",
        ),
        (
            AccessIntent::Write,
            &["issue", "create", "--title", "t"][..],
            "content_creating",
        ),
        (AccessIntent::Write, &["pr", "create", "--title", "t"][..], "content_creating"),
        (
            AccessIntent::Write,
            &["pr", "comment", "7", "--body", "x"][..],
            "content_creating",
        ),
        (
            AccessIntent::Write,
            &["pr", "review", "7", "--approve", "lgtm"][..],
            "content_creating",
        ),
        (
            AccessIntent::Write,
            &["issue", "edit", "7", "--add-label", "loom:blocked"][..],
            "other_write",
        ),
        (AccessIntent::Write, &["pr", "merge", "7"][..], "other_write"),
        (AccessIntent::Read, &["issue", "list"][..], "read"),
    ] {
        let (_, spans, _) = run(inv(intent, args), "echo ok");
        assert_eq!(attr(&spans[0], "github.access_intent"), Some(intent.as_str()));
        assert_eq!(attr(&spans[0], "github.write_class"), Some(want), "{args:?}");
    }
    // The class is a closed token: the comment body reaches no attribute.
    let (_, spans, _) = run(
        inv(AccessIntent::Write, &["pr", "comment", "7", "--body", "s3cret-pr-body"]),
        "echo ok",
    );
    assert_eq!(attr(&spans[0], "github.write_class"), Some("content_creating"));
    for (key, value) in &spans[0].attributes {
        assert!(!value.contains("s3cret-pr-body"), "{key} carries the comment body");
    }
}

/// #17574: a `gh api` write is read by its route template and gh's own
/// method rule, so the sites that post through `gh api` count with the
/// porcelain commands. A `POST` elsewhere, any other method, and a GraphQL
/// mutation (whose route does not say what it creates) are `other_write`.
#[test]
fn an_api_post_to_a_content_endpoint_is_content_creating() {
    let api = |args: &[&str]| {
        GhInvocation::new(
            Operation::new("api.rest"),
            AccessIntent::Write,
            GhTarget::repo("acme/widgets").unwrap(),
            Duration::from_secs(10),
        )
        .parent(ParentContext::Missing)
        .args(args)
    };
    for (args, want) in [
        (
            &["api", "-X", "POST", "repos/acme/widgets/issues/7/comments"][..],
            "content_creating",
        ),
        // Fields make it a `POST` by gh's own rule, with no `-X`.
        (&["api", "repos/acme/widgets/issues", "-f", "title=t"][..], "content_creating"),
        (&["api", "-X", "POST", "repos/acme/widgets/pulls"][..], "content_creating"),
        (
            &["api", "-X", "POST", "repos/acme/widgets/pulls/7/reviews"][..],
            "content_creating",
        ),
        (
            &[
                "api",
                "-X",
                "POST",
                "repos/acme/widgets/pulls/7/comments/99/replies",
            ][..],
            "content_creating",
        ),
        (&["api", "-X", "POST", "repos/acme/widgets/issues/7/labels"][..], "other_write"),
        (&["api", "-X", "PUT", "repos/acme/widgets/issues/7/lock"][..], "other_write"),
        (
            &[
                "api",
                "graphql",
                "-f",
                "query=mutation{createComment(..){}}",
            ][..],
            "other_write",
        ),
    ] {
        let (_, spans, _) = run(api(args), "echo ok");
        assert_eq!(attr(&spans[0], "github.write_class"), Some(want), "{args:?}");
    }
    // The same endpoint, read: a `GET` is a read whatever the route says.
    let (_, spans, _) =
        run(read_op().args(["api", "repos/acme/widgets/issues/7/comments"]), "echo ok");
    assert_eq!(
        attr(&spans[0], "github.route"),
        Some("/repos/{owner}/{repo}/issues/{n}/comments")
    );
    assert_eq!(attr(&spans[0], "github.write_class"), Some("read"));
}

/// #17574: a content-creating command is `content_creating` whatever its
/// site declared — the count is what GitHub saw. Every other call follows
/// the declaration (`github.access_intent`).
#[test]
fn a_content_creating_command_counts_whatever_the_site_declared() {
    let misdeclared = GhInvocation::new(
        Operation::new("api.rest"),
        AccessIntent::Read,
        GhTarget::None,
        Duration::from_secs(10),
    )
    .parent(ParentContext::Missing)
    .args(["issue", "comment", "7", "--body", "x"]);
    let (_, spans, _) = run(misdeclared, "echo ok");
    assert_eq!(attr(&spans[0], "github.access_intent"), Some("read"));
    assert_eq!(attr(&spans[0], "github.write_class"), Some("content_creating"));
}

#[test]
fn write_class_vocabulary_is_closed() {
    use super::super::route::WriteClass;
    let names: BTreeSet<_> = WriteClass::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(names.len(), WriteClass::ALL.len(), "duplicate write class name");
    for class in WriteClass::ALL {
        assert_eq!(class.as_str(), class.as_str().to_ascii_lowercase());
        assert!(!class.as_str().contains('/'), "a class is a token, never a path");
    }
}

// #12256: the tick's forge calls parent to its span.
#[test]
fn a_thread_parent_is_the_ambient_parent_until_its_guard_drops() {
    set_test_ambient(None, None);
    assert_eq!(ParentContext::ambient(), ParentContext::Missing);
    let tick = TraceContext::derived("loom.dispatch.tick", &["2026-10-15T00:00:00Z"]);
    {
        let _g = enter_parent(Some(tick.clone()));
        assert_eq!(ParentContext::ambient(), ParentContext::Parent(tick.clone()));
        let inv = GhInvocation::new(
            Operation::new("issue.list"),
            AccessIntent::Read,
            GhTarget::None,
            Duration::from_secs(5),
        );
        let span = InvocationSpan::open(&inv);
        assert_eq!(span.parent_span_id.as_ref(), Some(&tick.span_id));
        assert_eq!(span.context.trace_id, tick.trace_id);
        // Another thread does not see it.
        std::thread::spawn(|| assert_eq!(thread_parent(), None))
            .join()
            .unwrap();
    }
    assert_eq!(ParentContext::ambient(), ParentContext::Missing);
}

fn sweep_span_attrs() -> SpanRecord {
    let (_, mut spans, _) = run(read_op(), "true");
    spans.remove(0)
}

#[test]
fn a_thread_sweep_stamps_sweep_id_and_role_until_its_guard_drops() {
    set_test_ambient(None, None);
    {
        let _g = enter_sweep("step-builder-1-2", Some("builder"));
        let rec = sweep_span_attrs();
        assert_eq!(attr(&rec, "loom.sweep_id"), Some("step-builder-1-2"));
        assert_eq!(attr(&rec, "loom.role"), Some("builder"));
        std::thread::spawn(|| assert_eq!(ambient_sweep(), (None, None)))
            .join()
            .unwrap();
    }
    let rec = sweep_span_attrs();
    assert_eq!(attr(&rec, "loom.sweep_id"), None);
    assert_eq!(attr(&rec, "loom.role"), None);
}

#[test]
fn env_sourced_sweep_identity_omits_absent_and_blank_values() {
    let s = |v: &str| Some(v.to_string());
    assert_eq!(sweep_identity(s("sw-1"), s("judge")), (s("sw-1"), s("judge")));
    assert_eq!(sweep_identity(s("sw-1"), None), (s("sw-1"), None));
    assert_eq!(sweep_identity(s("sw-1"), s("  ")), (s("sw-1"), None));
    assert_eq!(sweep_identity(s(""), s("judge")), (None, None));
    assert_eq!(sweep_identity(None, s("judge")), (None, None));
}

fn api_op(intent: AccessIntent) -> GhInvocation {
    GhInvocation::new(
        Operation::new("api.rest"),
        intent,
        GhTarget::repo("acme/widgets").unwrap(),
        Duration::from_secs(10),
    )
    .parent(ParentContext::Missing)
    .args(["api", "repos/acme/widgets/issues"])
}

/// #12310: every span carries `loom.forge.purpose`: a write is `write`, a
/// read `gate` unless its site marked it discovery (or gave it a deferrable
/// class), and the request header goes out on the discovery `gh api` read
/// alone.
#[test]
fn purpose_is_on_every_span_and_the_header_only_on_discovery() {
    let echo = "echo \"$@\"";
    let cases = [
        (api_op(AccessIntent::Read), "gate", false),
        (api_op(AccessIntent::Read).discovery(), "discovery", true),
        (
            api_op(AccessIntent::Read).read_class(crate::gh_invocation::ReadClass::Hygiene),
            "hygiene",
            false,
        ),
        (
            api_op(AccessIntent::Read).read_class(crate::gh_invocation::ReadClass::Observability),
            "observability",
            false,
        ),
        // A write is a write whatever else is set on it.
        (api_op(AccessIntent::Write).discovery(), "write", false),
    ];
    for (inv, purpose, header) in cases {
        let (result, spans, _) = run(inv, echo);
        assert_eq!(attr(&spans[0], "loom.forge.purpose"), Some(purpose));
        let argv = stdout_of(result);
        assert_eq!(argv.contains("loom.forge.purpose: discovery"), header, "{purpose}: {argv}");
    }
    // A scope marks the calls built inside it, and only those.
    let scoped = {
        let _scope = crate::gh_invocation::purpose::discovery();
        api_op(AccessIntent::Read)
    };
    let (_, spans, _) = run(scoped, "echo ok");
    assert_eq!(attr(&spans[0], "loom.forge.purpose"), Some("discovery"));
    let (_, spans, _) = run(api_op(AccessIntent::Read), "echo ok");
    assert_eq!(attr(&spans[0], "loom.forge.purpose"), Some("gate"));
    // Porcelain cannot take `-H`: tagged, but argv untouched.
    let porcelain = op(GhTarget::repo("acme/widgets").unwrap(), Duration::from_secs(10))
        .args(["issue", "list"])
        .discovery();
    let (result, spans, _) = run(porcelain, "echo \"$@\"");
    assert_eq!(attr(&spans[0], "loom.forge.purpose"), Some("discovery"));
    assert_eq!(stdout_of(result).trim(), "issue list");
}

/// #12310: the gateway's quota-reserve `429` on a discovery read is counted
/// as its own outcome, names `reserve` as the fallback reason, ends the
/// tick's discovery (the next discovery read is not sent) and never reaches
/// the rate-limit breaker.
#[test]
fn a_reserve_refusal_is_its_own_outcome_and_leaves_the_breaker_alone() {
    use crate::observability::ops::forge_calls;
    use crate::rate_limit_breaker::{
        global_observe_failure, with_test_global, RateLimitBreakerConfig, SharedRateLimitBreaker,
    };
    let refusal = "echo 'gh: loom-gateway-reserve: discovery refused (HTTP 429)' >&2; exit 1";
    let breaker =
        std::sync::Arc::new(SharedRateLimitBreaker::new(RateLimitBreakerConfig::default()));
    crate::gh_invocation::purpose::reopen_discovery();
    let _ = forge_calls::drain_points();
    with_test_global(breaker.clone(), || {
        let (_, spans, _) = run(api_op(AccessIntent::Read).discovery(), refusal);
        assert_eq!(attr(&spans[0], "loom.discovery.fallback_reason"), Some("reserve"));
        let text = "gh: loom-gateway-reserve: discovery refused (HTTP 429)";
        assert!(global_observe_failure(text, "test").is_none());
    });
    assert!(!breaker.is_suppressed(chrono::Utc::now()), "the breaker is untouched");
    let points = forge_calls::drain_points();
    let point = points
        .iter()
        .find(|p| p.labels.get("outcome").map(String::as_str) == Some("reserve_refused"))
        .expect("a reserve_refused series");
    assert_eq!(point.labels.get("purpose").map(String::as_str), Some("discovery"));
    assert!(crate::gh_invocation::purpose::discovery_ended());
    // The tick's remaining discovery is deferred, a gate read still goes out.
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(tmp.path(), "echo sent");
    let shed = api_op(AccessIntent::Read)
        .discovery()
        .program(&program)
        .execute();
    assert!(matches!(shed, Ok(GhCompletion::DeadlineReached)), "{shed:?}");
    let (gate, _, _) = run(api_op(AccessIntent::Read), "echo sent");
    assert_eq!(stdout_of(gate).trim(), "sent");
    crate::gh_invocation::purpose::reopen_discovery();
}

/// #10755: a 304 is the normal answer to a conditional read — an OK span, no
/// failure line — while a real HTTP error still fails loudly.
#[test]
fn a_304_is_an_ok_span_with_no_failure_record_but_a_404_is_an_error() {
    let inv = || read_op().args(["api", "--include", "repos/acme/widgets/issues"]);
    let (_, spans, records) = run(inv(), "printf 'HTTP/2.0 304 Not Modified\\r\\n\\r\\n'; exit 1");
    assert_eq!(attr(&spans[0], "github.outcome"), Some("not_modified"));
    assert_eq!(spans[0].status, SpanStatus::Ok);
    assert!(records.is_empty(), "{records:?}");

    let (_, spans, records) = run(inv(), "printf 'HTTP/2.0 404 Not Found\\r\\n\\r\\n'; exit 1");
    assert_eq!(attr(&spans[0], "github.outcome"), Some("exit_nonzero"));
    assert_eq!(spans[0].status, SpanStatus::Error);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].outcome, Outcome::ExitNonzero);

    // No status evidence: never guessed into a success.
    let (_, spans, records) = run(read_op().args(["issue", "list"]), "exit 1");
    assert_eq!(spans[0].status, SpanStatus::Error);
    assert_eq!(records.len(), 1);
}

#[test]
fn a_graphql_write_span_carries_the_explicit_pr_number() {
    let graphql = |named: bool| {
        let inv = GhInvocation::new(
            Operation::new("merge_queue.enqueue"),
            AccessIntent::Write,
            GhTarget::repo("acme/widgets").unwrap(),
            Duration::from_secs(10),
        )
        .parent(ParentContext::Missing)
        .args(["api", "graphql", "-f", "pullRequestId=PR_kwDOabc"]);
        if named {
            inv.number(4242)
        } else {
            inv
        }
    };
    let (_, spans, _) = run(graphql(true), "echo ok");
    assert_eq!(attr(&spans[0], "github.number"), Some("4242"));
    // Without the explicit number, argv names none: the attribute is absent.
    let (_, spans, _) = run(graphql(false), "echo ok");
    assert_eq!(attr(&spans[0], "github.number"), None);
}

// #16167: a clean successful read is exported 1 in READ_SAMPLE_EVERY through
// the ops sink; a failure, a write or an unusual billing always is.

fn billed(class: super::super::billing::BillingClass) -> super::super::billing::Billing {
    super::super::billing::Billing::sent(
        Some(200),
        "",
        Some(1),
        class,
        "core",
        &super::super::accounting::cred_of_with(None, false),
        "reader",
    )
}

/// A span for `inv` whose ID is (not) in the sample, found by trying
/// invocation keys in order: the ID is derived, so the search is
/// deterministic and the key found lands the same way every time.
fn span_in_sample(inv: &GhInvocation, sampled: bool, at: DateTime<Utc>) -> InvocationSpan {
    (0..10_000)
        .map(|i| InvocationSpan::open_at(inv, at, format!("7.{i}")))
        .find(|s| read_sampled(&s.context.span_id) == sampled)
        .expect("some key lands in each residue class")
}

#[test]
fn read_sampling_is_deterministic_uniform_and_exactly_the_residue_rule() {
    set_test_read_sample_every(Some(READ_SAMPLE_EVERY));
    let at = Utc::now();
    let inv = read_op();
    let spans: Vec<_> = (0..2_000)
        .map(|i| InvocationSpan::open_at(&inv, at, format!("7.{i}")))
        .collect();
    let taken: Vec<_> = spans
        .iter()
        .map(|s| read_sampled(&s.context.span_id))
        .collect();
    // The same facts decide the same way, every time: a replay agrees.
    for s in &spans {
        let again = InvocationSpan::open_at(&inv, at, s.invocation.clone());
        assert_eq!(read_sampled(&again.context.span_id), read_sampled(&s.context.span_id));
    }
    // Uniform: the share taken is the period's, give or take sampling noise.
    let rate = taken.iter().filter(|t| **t).count() as f64 / taken.len() as f64;
    assert!(
        (rate - 1.0 / READ_SAMPLE_EVERY as f64).abs() < 0.03,
        "took {rate} of {}",
        taken.len()
    );
    assert!(taken.iter().any(|t| *t) && taken.iter().any(|t| !*t));
    // The whole rule is the ID's residue.
    for s in &spans {
        let v = u64::from_str_radix(s.context.span_id.as_str(), 16).unwrap();
        assert_eq!(read_sampled(&s.context.span_id), v.is_multiple_of(READ_SAMPLE_EVERY));
    }
    set_test_read_sample_every(None);
}

#[test]
fn failures_writes_and_unusual_billing_are_always_exported_only_clean_reads_sample() {
    use super::super::billing::BillingClass;
    set_test_read_sample_every(Some(READ_SAMPLE_EVERY));
    let at = Utc::now();
    let not_sent = super::super::billing::Billing::not_sent(
        "core",
        &super::super::accounting::cred_of_with(None, false),
        "reader",
    );
    for sampled in [true, false] {
        let id = span_in_sample(&read_op(), sampled, at).context.span_id;
        // A clean successful read, full-priced or a free 304: exactly the sample.
        assert_eq!(exported(&read_op(), Outcome::Ok, &billed(BillingClass::Ok), &id), sampled);
        assert_eq!(
            exported(&read_op(), Outcome::NotModified, &billed(BillingClass::NotModified), &id),
            sampled
        );
        // Every failure, whatever it was billed.
        for outcome in Outcome::ALL.into_iter().filter(|o| o.is_failure()) {
            assert!(exported(&read_op(), outcome, &not_sent, &id), "{outcome:?}");
        }
        // A write, clean or not.
        for billing in [
            BillingClass::Ok,
            BillingClass::RateLimited,
            BillingClass::Error,
        ] {
            assert!(exported(&api_op(AccessIntent::Write), Outcome::Ok, &billed(billing), &id));
        }
        // A read GitHub billed as a limit — the "rate-limited success" — or
        // anything else unusual, on an ok process outcome.
        for billing in [
            BillingClass::RateLimited,
            BillingClass::SecondaryLimited,
            BillingClass::Error,
            BillingClass::NotSent,
        ] {
            assert!(
                exported(&read_op(), Outcome::Ok, &billed(billing), &id),
                "{}",
                billing.as_str()
            );
        }
    }
    set_test_read_sample_every(None);
}

#[test]
fn a_sampled_out_read_is_dropped_on_the_ops_sink_path_only() {
    set_test_read_sample_every(Some(READ_SAMPLE_EVERY));
    let at = Utc::now();
    let inv = read_op();
    let clean = billed(super::super::billing::BillingClass::Ok);
    let in_sample = span_in_sample(&inv, true, at).invocation;
    let out_of_sample = span_in_sample(&inv, false, at).invocation;
    assert_ne!(in_sample, out_of_sample);

    // Ops sink: the in-sample read is emitted, the sampled-out one is not.
    let (_, captured) = capture(|| {
        InvocationSpan::open_at(&inv, at, in_sample.clone()).finish(
            &inv,
            GhBinSource::EnvOverride,
            Outcome::Ok,
            Some(0),
            &clean,
        )
    });
    assert_eq!(captured.spans.len(), 1);
    let (_, captured) = capture(|| {
        InvocationSpan::open_at(&inv, at, out_of_sample.clone()).finish(
            &inv,
            GhBinSource::EnvOverride,
            Outcome::Ok,
            Some(0),
            &clean,
        )
    });
    assert!(captured.spans.is_empty(), "a sampled-out successful read is not exported");

    // A failed read at the same key: still an error span and a local record.
    let tmp = tempfile::tempdir().unwrap();
    let records = tmp.path().join("records");
    set_test_record_dir(Some(records.clone()));
    let (_, captured) = capture(|| {
        InvocationSpan::open_at(&inv, at, out_of_sample.clone()).finish(
            &inv,
            GhBinSource::EnvOverride,
            Outcome::ExitNonzero,
            Some(1),
            &billed(super::super::billing::BillingClass::Error),
        )
    });
    set_test_record_dir(None);
    assert_eq!(captured.spans.len(), 1);
    assert_eq!(captured.spans[0].status, SpanStatus::Error);
    assert_eq!(read_records(&records).len(), 1);

    // The journal delivery never samples: the sampled-out key is journalled.
    let sweep = TraceContext::derived("sweep", &["acme/widgets", "sweep-issue-16167-1"]);
    let context_file = tmp
        .path()
        .join("trace-context")
        .join("sweep-issue-16167-1.json");
    set_test_ambient(Some(&sweep.traceparent()), Some(context_file.clone()));
    let journalled = read_op().parent(ParentContext::Parent(sweep.clone()));
    without_global_sink(|| {
        InvocationSpan::open_at(&journalled, at, out_of_sample.clone()).finish(
            &journalled,
            GhBinSource::EnvOverride,
            Outcome::Ok,
            Some(0),
            &clean,
        )
    });
    set_test_ambient(None, None);
    let spans = Journal::for_context(&context_file).completed().unwrap();
    assert_eq!(spans.len(), 1, "the journal path is not sampled");
    assert_eq!(spans[0].context.trace_id, sweep.trace_id);
    set_test_read_sample_every(None);
}

#[test]
fn read_sample_period_is_pinned_and_test_threads_default_to_every_read() {
    assert_eq!(READ_SAMPLE_EVERY, 10, "see the constant's doc for the measurement behind it");
    set_test_read_sample_every(None);
    assert_eq!(read_sample_every(), 1);
}

/// #17574: a recognized content creation is never left out by read sampling,
/// whatever its site declared — the budget counts these spans. Production
/// period, an ID outside the sample: the creation is still exported through
/// the ops sink, while a plain read at the same key is not.
#[test]
fn a_content_creation_declared_a_read_is_never_sampled_out() {
    set_test_read_sample_every(Some(READ_SAMPLE_EVERY));
    let at = Utc::now();
    let clean = billed(super::super::billing::BillingClass::Ok);
    let comment = read_op().args(["issue", "comment", "7", "--body", "x"]);
    let out_of_sample = span_in_sample(&comment, false, at);
    assert!(!read_sampled(&out_of_sample.context.span_id));
    assert!(exported(&comment, Outcome::Ok, &clean, &out_of_sample.context.span_id));
    let key = out_of_sample.invocation.clone();
    let (_, captured) = capture(|| {
        InvocationSpan::open_at(&comment, at, key).finish(
            &comment,
            GhBinSource::EnvOverride,
            Outcome::Ok,
            Some(0),
            &clean,
        )
    });
    assert_eq!(captured.spans.len(), 1, "a creation is exported out of sample");
    assert_eq!(attr(&captured.spans[0], "github.write_class"), Some("content_creating"));
    // The same declared read that creates nothing stays sampled.
    let list = read_op().args(["issue", "list"]);
    let id = span_in_sample(&list, false, at).context.span_id;
    assert!(!exported(&list, Outcome::Ok, &clean, &id));
    set_test_read_sample_every(None);
}

/// #17574: the #10025 GraphQL `addComment` fallback posts a comment through
/// `/graphql`, booked under the inventoried `comment.create`: its span is
/// `content_creating`. The node-id lookup before it is a read.
#[test]
fn the_graphql_comment_fallback_is_content_creating() {
    let graphql = |op: &'static str, intent, forge_op| {
        GhInvocation::new(Operation::new(op), intent, GhTarget::None, Duration::from_secs(10))
            .parent(ParentContext::Missing)
            .forge_op(forge_op)
            .args(["api", "graphql", "--input", "/dev/null"])
    };
    let (_, spans, _) = run(
        graphql(
            "comment.graphql_add",
            AccessIntent::Write,
            crate::forge_call_stats::ops::COMMENT_CREATE,
        ),
        "echo ok",
    );
    assert_eq!(attr(&spans[0], "github.route"), Some("/graphql"));
    assert_eq!(attr(&spans[0], "github.write_class"), Some("content_creating"));
    let (_, spans, _) = run(
        graphql(
            "comment.graphql_subject_id",
            AccessIntent::Read,
            crate::forge_call_stats::ForgeOp::uninventoried("test"),
        ),
        "echo ok",
    );
    assert_eq!(attr(&spans[0], "github.write_class"), Some("read"));
}
