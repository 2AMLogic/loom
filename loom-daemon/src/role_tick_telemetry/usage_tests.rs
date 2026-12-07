//! Role-tick usage spans (Issue #9303): execution scope under the tick root.

use chrono::TimeZone as _;

use super::*;
use crate::telemetry::trace::TraceContext;

fn rows() -> Vec<ModelUsageTotals> {
    let row = |model: &str, n: i64| ModelUsageTotals {
        model: model.into(),
        speed: "standard".into(),
        service_tier: "standard".into(),
        input: n,
        cache_read: n * 10,
        cache_write_5m: n,
        cache_write_1h: n,
        output: n * 2,
        ..ModelUsageTotals::default()
    };
    vec![row("claude-opus-5", 100), row("claude-haiku-4-5", 7)]
}

/// The tick-level facts a usage span needs: its trace and end time.
struct Facts {
    trace: RoleTrace,
    ended_at: DateTime<Utc>,
}

fn facts() -> Facts {
    let started_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
    let execution = crate::observability::lifecycle::role_execution_id("judge", started_at);
    Facts {
        trace: RoleTrace {
            context: TraceContext::derived("execution", &["rjwalters/usage", &execution]),
            execution,
            started_at,
            failure: None,
            judge: None,
        },
        ended_at: started_at + chrono::Duration::seconds(60),
    }
}

#[test]
fn execution_usage_is_journalled_under_the_tick_root_in_the_tick_journal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let facts = facts();
    journal_execution(root, &facts.trace, "judge", facts.ended_at, Some("claude"), None, &rows());
    // A re-emit (same deterministic ids) is skipped.
    journal_execution(root, &facts.trace, "judge", facts.ended_at, Some("claude"), None, &rows());
    let store = TraceStore::new(root);
    let spans = Journal::for_context(&store.path(root, &facts.trace.execution))
        .completed()
        .unwrap();
    assert_eq!(spans.len(), 2);
    for span in &spans {
        assert_eq!(span.parent_span_id.as_ref(), Some(&facts.trace.context.span_id));
        assert_eq!(span.attributes["loom.usage.scope"], "execution");
        assert_eq!(span.attributes["loom.runtime"], "claude");
    }
}

/// One invocation's own lines as the runner reads them back off the per-role
/// log: the header, then what the child wrote after it.
fn own_invocation(child_output: &str) -> String {
    format!(
        "\n==== loom-daemon role_runner: 2026-12-01T04:14:46Z ====\n{}claude\n{child_output}",
        crate::launch_record::RUNTIME_RESOLVED_MARKER,
    )
}

/// The `# LOOM_RUNTIME_PREFERENCE` marker of a preference walk that fell
/// through to a governed metered tap (#8555), as the child writes it into its
/// launch's own lines.
const BACKSTOP_MARKER: &str =
    "# LOOM_RUNTIME_PREFERENCE order=claude,codex tier=2 tap=claude:cerebras source=preference backstop=1/4\n";

#[test]
fn a_metered_backstop_tick_is_api_billed_on_execution_usage() {
    use crate::role_tick_telemetry::LaunchOutput;
    let output = LaunchOutput::read(Some(&own_invocation(BACKSTOP_MARKER)));
    let billing = crate::role_tick_telemetry::tick_llm_billing(
        None,
        None,
        Some("claude:quick-cerebras"),
        output.metered_backstop,
    );
    assert_eq!(billing.billing, "api");
    assert_eq!(billing.credential_kind.as_deref(), Some("api-key"));
    assert_eq!(billing.profile.as_deref(), Some("quick-cerebras"));

    let facts = facts();
    let execution = execution_usage(
        &facts.trace,
        "judge",
        facts.ended_at,
        Some("claude"),
        Some(&billing),
        &rows(),
        &Pricing::with(None),
    );
    assert!(!execution.is_empty());
    for span in &execution {
        assert_eq!(span.attributes["llm.billing"], "api");
        assert_eq!(span.attributes["llm.credential.kind"], "api-key");
        assert_eq!(span.attributes["llm.provider.profile"], "quick-cerebras");
    }
}

/// Issue #16403: the metered-backstop marker is read off the invocation's OWN
/// region, which is all the reader is ever handed — the per-role log's earlier
/// markers never reach it. A static-path launch writes no marker and is billed
/// `subscription`/`oauth-pool`; the worked case of an earlier metered-backstop
/// tick in the same log is `tests.rs`'s
/// `a_claude_tick_after_a_metered_backstop_one_is_subscription_billed`.
#[test]
fn a_static_path_launch_writes_no_marker_and_is_subscription_billed() {
    use crate::role_tick_telemetry::LaunchOutput;
    let output = LaunchOutput::read(Some(&own_invocation("done\n")));
    assert!(!output.metered_backstop, "a static-path launch writes no marker");
    assert!(!LaunchOutput::read(None).metered_backstop, "nothing read, nothing metered");

    let claude =
        crate::role_tick_telemetry::tick_llm_billing(None, None, None, output.metered_backstop);
    assert_eq!(claude.billing, "subscription");
    assert_eq!(claude.credential_kind.as_deref(), Some("oauth-pool"));
    let unreadable = crate::role_tick_telemetry::tick_llm_billing(None, None, None, false);
    assert_eq!(unreadable.billing, "subscription", "an unreadable log defaults to not metered");
}

/// Issue #16403 edge cases: no run header at all (pre-launch notes only) is
/// not metered, and a marker under a LATER quoted header is not this
/// invocation's — the region ends at the next header, like its session ids.
#[test]
fn a_backstop_marker_outside_the_invocations_region_is_not_metered() {
    use crate::role_tick_telemetry::LaunchOutput;
    let notes = format!("{}session id: 11111111-2222-3333-4444-555555555555\n", BACKSTOP_MARKER);
    assert!(
        !LaunchOutput::read(Some(&notes)).metered_backstop,
        "no header, no invocation, no marker"
    );
    let quoted = format!(
        "{}quoted: ==== loom-daemon role_runner: other ====\n{BACKSTOP_MARKER}",
        own_invocation("done\n")
    );
    assert!(
        !LaunchOutput::read(Some(&quoted)).metered_backstop,
        "a later quoted header's marker belongs to that body, not this invocation"
    );
}

/// Issue #16422: the marker is read anchored at the start of a line. A
/// transcript line that merely quotes `LOOM_RUNTIME_PREFERENCE … backstop=`
/// mid-line inside the invocation's own region is not a marker the launch
/// wrote, so it does not bill the tick `api`; a real marker line still does,
/// with or without leading whitespace, and a marker without a `backstop=`
/// token is not metered.
#[test]
fn a_mid_line_echo_of_the_backstop_marker_is_not_metered() {
    use crate::role_tick_telemetry::LaunchOutput;
    let metered = |child_output: &str| {
        LaunchOutput::read(Some(&own_invocation(child_output))).metered_backstop
    };
    let echo =
        "agent: saw `# LOOM_RUNTIME_PREFERENCE order=claude tap=x backstop=1/4` in the log\n";
    assert!(!metered(echo), "a mid-line echo is not a marker line");
    assert!(
        !metered(&format!("$ grep PREFERENCE log\nlog:{}", BACKSTOP_MARKER)),
        "a prefixed (grep-style) copy is not a marker line"
    );

    assert!(metered(BACKSTOP_MARKER), "a column-0 marker line still bills api");
    assert!(
        metered(&format!("  {BACKSTOP_MARKER}")),
        "a marker line with leading whitespace still matches"
    );
    assert!(
        metered(&format!("{echo}{BACKSTOP_MARKER}")),
        "a real marker after an echo still bills api"
    );
    assert!(
        metered(&format!("{BACKSTOP_MARKER}{echo}")),
        "a later echo is skipped, so the real marker before it is the one read"
    );
    assert!(
        !metered("# LOOM_RUNTIME_PREFERENCE order=claude,codex tier=1 source=preference\n"),
        "a marker line with no backstop= token is not metered"
    );
}

#[test]
fn a_plain_claude_tick_is_subscription_and_a_launch_record_wins() {
    let claude = crate::role_tick_telemetry::tick_llm_billing(None, None, None, false);
    assert_eq!(claude.billing, "subscription");
    assert_eq!(claude.credential_kind.as_deref(), Some("oauth-pool"));
    let codex = crate::role_tick_telemetry::tick_llm_billing(None, Some("codex"), None, false);
    assert_eq!(codex.credential_kind.as_deref(), Some("chatgpt-seat"));
    let record = crate::launch_record::RuntimeAttribution {
        runtime: "pi".into(),
        provider: None,
        model: None,
        profile: Some("zai-flash".into()),
        llm_billing: Some("subscription".into()),
        llm_credential_kind: Some("api-key".into()),
    };
    let zai = crate::role_tick_telemetry::tick_llm_billing(Some(&record), None, None, true);
    assert_eq!(zai.billing, "subscription");
    assert_eq!(zai.profile.as_deref(), Some("zai-flash"));
}

#[test]
fn a_transcript_sourced_tick_reads_as_claude_and_a_named_runtime_wins() {
    use crate::usage_source::UsageSource;
    assert_eq!(span_runtime(None, UsageSource::ClaudeTranscripts), Some("claude"));
    assert_eq!(span_runtime(Some(""), UsageSource::ClaudeTranscripts), Some("claude"));
    assert_eq!(span_runtime(Some("codex"), UsageSource::CodexSessionRollouts), Some("codex"));
    assert_eq!(span_runtime(Some("opencode"), UsageSource::OpenCodeSessionDb), Some("opencode"));
    assert_eq!(span_runtime(None, UsageSource::PiLaunchStream), None, "never guessed");
}

/// #14566: a step whose usage was unreadable journals one `usage_missing` span
/// under the tick root, once however often it is emitted.
#[test]
fn missing_usage_is_journalled_once_under_the_tick_root_with_its_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let facts = facts();
    for _ in 0..2 {
        journal_missing(
            root,
            &facts.trace,
            "builder",
            facts.ended_at,
            Some("opencode"),
            UsageMissing::SessionNotFound,
        );
    }
    let store = TraceStore::new(root);
    let spans = Journal::for_context(&store.path(root, &facts.trace.execution))
        .completed()
        .unwrap();
    let [span] = spans.as_slice() else {
        panic!("one span: {spans:?}");
    };
    assert_eq!(span.name, crate::telemetry::trace::SpanName::RuntimeUsageMissing);
    assert_eq!(span.parent_span_id.as_ref(), Some(&facts.trace.context.span_id));
    assert_eq!(span.attributes["loom.usage.missing_reason"], "session_not_found");
    assert_eq!(span.attributes["loom.role"], "builder");
    assert_eq!(span.attributes["loom.runtime"], "opencode");
    assert_eq!(span.attributes["loom.lane"], "role_tick");
}

#[test]
fn journal_execution_propagates_tick_context_and_lane() {
    use crate::observability::lifecycle::RoleTrace;
    use crate::telemetry::trace::{SpanName, SpanStatus, TraceAttributes};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = "role-ratification-ee-99";
    let store = TraceStore::new(root);
    let saved = store.load_or_create(root, exec).unwrap();
    let journal = Journal::for_context(&store.path(root, exec));
    let t0 = chrono::Utc::now() - chrono::Duration::seconds(30);

    let root_span = journal
        .start(
            saved.context.clone(),
            None,
            SpanName::RoleAttempt,
            t0,
            TraceAttributes::from([
                ("loom.repo".into(), "2amlogic/2am".into()),
                ("loom.pr_number".into(), "512".into()),
                ("loom.issue".into(), "900".into()),
                ("loom.story_points".into(), "8".into()),
                ("loom.role".into(), "judge".into()),
            ]),
        )
        .unwrap();
    let run_span = journal
        .start(
            saved.context.child(),
            Some(&saved.context),
            SpanName::RuntimeRun,
            t0,
            TraceAttributes::from([
                ("loom.runtime".into(), "claude".into()),
                ("loom.model".into(), "opus".into()),
                ("loom.effort".into(), "high".into()),
            ]),
        )
        .unwrap();
    journal
        .finish(
            &run_span,
            t0 + chrono::Duration::seconds(20),
            SpanStatus::Ok,
            TraceAttributes::new(),
        )
        .unwrap();
    journal
        .finish(
            &root_span,
            t0 + chrono::Duration::seconds(25),
            SpanStatus::Ok,
            TraceAttributes::new(),
        )
        .unwrap();

    let role_trace = RoleTrace {
        execution: exec.into(),
        context: saved.context.clone(),
        started_at: t0,
        failure: None,
        judge: None,
    };
    let rows = vec![ModelUsageTotals {
        model: "claude-opus-5".into(),
        speed: "standard".into(),
        service_tier: "standard".into(),
        input: 100,
        output: 50,
        cache_read: 400,
        cache_write_5m: 20,
        cache_write_1h: 0,
        ..ModelUsageTotals::default()
    }];
    journal_execution(
        root,
        &role_trace,
        "judge",
        t0 + chrono::Duration::seconds(25),
        Some("claude"),
        None,
        &rows,
    );

    let completed = journal.completed().unwrap();
    let usage = completed
        .iter()
        .find(|s| s.name == SpanName::RuntimeUsage)
        .expect("usage span journalled");
    assert_eq!(usage.attributes["loom.lane"], "ratification");
    assert_eq!(usage.attributes["loom.repo"], "2amlogic/2am");
    assert_eq!(usage.attributes["loom.pr_number"], "512");
    assert_eq!(usage.attributes["loom.issue"], "900");
    assert_eq!(usage.attributes["loom.story_points"], "8");
    assert_eq!(usage.attributes["loom.effort"], "high");
    assert_eq!(usage.attributes["loom.configured_model"], "opus");
    assert_eq!(usage.attributes["loom.model"], "claude-opus-5");
}

/// #16148: a role invocation's output is read once — the Codex banner
/// (#14664), the OpenCode `sessionID`s, and whether a session started at all —
/// all from the invocation's own lines: a later quoted header ends them.
#[test]
fn launch_output_reads_ids_and_evidence_from_the_invocations_own_lines() {
    use crate::role_tick_telemetry::LaunchOutput;
    use crate::usage_source::{NativeSessionIds, SessionEvidence};
    const BANNER: &str = "11111111-2222-3333-4444-555555555555";
    assert_eq!(LaunchOutput::read(None), LaunchOutput::default());

    let output = format!(
        "\n==== loom-daemon role_runner: curator ====\n{}\nsession id: {BANNER}\n{}\n",
        r#"{"type":"message","sessionID":"ses_b"}"#, r#"{"type":"message","sessionID":"ses_a"}"#,
    );
    let read = LaunchOutput::read(Some(&output));
    assert_eq!(read.codex_session_id.as_deref(), Some(BANNER));
    assert_eq!(read.opencode_session_ids, vec!["ses_a", "ses_b"]);
    assert_eq!(read.evidence, SessionEvidence::Named);
    assert_eq!(
        read.session_ids(),
        NativeSessionIds {
            opencode: vec!["ses_a".into(), "ses_b".into()],
            codex: vec![BANNER.to_string()],
        }
    );

    let quoted = format!(
        "{output}quoted: ==== loom-daemon role_runner: other ====\n{}\n",
        r#"{"type":"message","sessionID":"ses_z"}"#
    );
    assert_eq!(
        LaunchOutput::read(Some(&quoted)).opencode_session_ids,
        vec!["ses_a", "ses_b"],
        "a quoted header's body is not this invocation's"
    );

    // Pre-launch notes only: no header, no opinion.
    let notes = format!("session id: {BANNER}\n{}\n", r#"{"type":"server_connected"}"#);
    assert_eq!(LaunchOutput::read(Some(&notes)), LaunchOutput::default());
}

/// Issue #16307: the launch record and the resolved-runtime marker are read
/// off the invocation's own lines too, by the same rule — so a Claude
/// invocation's say `runtime=claude` and carry no record, and a later quoted
/// header's record is not this invocation's.
#[test]
fn launch_output_reads_the_launch_record_and_marker_from_the_invocations_own_lines() {
    use crate::launch_record::RuntimeAttribution;
    use crate::role_tick_telemetry::LaunchOutput;
    const HEADER: &str = "\n==== loom-daemon role_runner: champion ====\n";
    const MARKER: &str = "# LOOM_RUNTIME_RESOLVED runtime=opencode\n";
    const RECORD: &str = concat!(
        "# LOOM_LAUNCH {\"schema\":1,\"runtime\":\"opencode\",\"provider\":\"zai\",",
        "\"model\":\"glm-5.4\",\"profile\":\"zai-full\",\"llmBilling\":\"subscription\"}\n",
    );
    let opencode = RuntimeAttribution {
        runtime: "opencode".into(),
        provider: Some("zai".into()),
        model: Some("glm-5.4".into()),
        profile: Some("zai-full".into()),
        llm_billing: Some("subscription".into()),
        llm_credential_kind: None,
    };

    let native = LaunchOutput::read(Some(&format!("{HEADER}{MARKER}{RECORD}stream\n")));
    assert_eq!(native.launch.as_ref(), Some(&opencode));
    assert_eq!(native.resolved_runtime.as_deref(), Some("opencode"));

    // A Claude invocation: its own marker, and no record to borrow.
    let claude = LaunchOutput::read(Some(&format!(
        "{HEADER}# LOOM_RUNTIME_RESOLVED runtime=claude\ndone\n"
    )));
    assert_eq!(claude.launch, None);
    assert_eq!(claude.resolved_runtime.as_deref(), Some("claude"));

    // A quoted later header and its record are not this invocation's.
    let quoted = LaunchOutput::read(Some(&format!(
        "{HEADER}# LOOM_RUNTIME_RESOLVED runtime=claude\n\
         quoted: ==== loom-daemon role_runner: prior ====\n{MARKER}{RECORD}"
    )));
    assert_eq!(quoted.launch, None);
    assert_eq!(quoted.resolved_runtime.as_deref(), Some("claude"));

    // Nothing read: nothing claimed.
    assert_eq!(LaunchOutput::read(None).launch, None);
    assert_eq!(LaunchOutput::read(None).resolved_runtime, None);
}
