//! Tests for the OpenCode step's final-message reader (Issue #16938).
//!
//! Every fixture is the shape a fleet worker's OpenCode installs wrote to its
//! `.loom/logs/step-*.log` on 2026-12-06 (the module doc's "Shape
//! provenance"): one JSON object per line, the counters and the text under
//! `part`. No value is real — the sessions, messages and prose are invented —
//! but the three endings are the issue's own evidence, and the reader was run
//! over that host's real step logs the same day: 38 Builder sessions ending
//! `stop` on an accepted line, two ending `length` with 31,999 reasoning
//! tokens, and one Judge ending `stop` on text with no line.

use super::*;
use crate::step_role::StepRole;
use crate::sweep_registry::step_spawn::capture::{
    length_capped_in, read_outcome_line, tick_outcome, StepEnd,
};
use crate::sweep_registry::step_spawn::span::sweep_close;
use crate::telemetry::trace::TraceContext;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ITEM: u32 = 42;
const SWEEP_ID: &str = "step-builder-42-1";
const BUILDER: Option<(&str, u32)> = Some(("builder", ITEM));

/// The step's own window: a dispatch to its end, ten minutes later.
fn window() -> (DateTime<Utc>, DateTime<Utc>) {
    use chrono::TimeZone as _;
    let started_at = Utc.with_ymd_and_hms(2026, 12, 6, 9, 47, 28).unwrap();
    (started_at, started_at + chrono::Duration::seconds(600))
}

fn common() -> TraceAttributes {
    [
        ("loom.role", "builder"),
        ("loom.sweep_id", SWEEP_ID),
        ("loom.runtime", "opencode"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

/// The counters of one finished message in the live shape.
fn tokens(reasoning: i64) -> serde_json::Value {
    json!({
        "total": 150_000 + reasoning,
        "input": 1_000,
        "output": 40,
        "reasoning": reasoning,
        "cache": {"write": 0, "read": 149_000},
    })
}

fn event(kind: &str, session: &str, part: serde_json::Value) -> String {
    let mut part = part;
    for (key, value) in [
        ("id", json!(format!("prt_{session}"))),
        ("messageID", json!(format!("msg_{session}"))),
        ("sessionID", json!(session)),
        ("snapshot", json!("file:default")),
    ] {
        part.as_object_mut().unwrap().insert(key.to_string(), value);
    }
    json!({
        "type": kind,
        "timestamp": 1_796_550_751_000_u64,
        "sessionID": session,
        "part": part,
    })
    .to_string()
}

fn step_start(session: &str) -> String {
    event("step_start", session, json!({"type": "step-start"}))
}

fn step_finish(session: &str, reason: &str, tokens: serde_json::Value) -> String {
    event(
        "step_finish",
        session,
        json!({"type": "step-finish", "reason": reason, "tokens": tokens, "cost": 0.01}),
    )
}

fn text(session: &str, text: &str) -> String {
    event(
        "text",
        session,
        json!({"type": "text", "text": text, "time": {"start": 1, "end": 2}}),
    )
}

fn tool_use(session: &str, output: &str) -> String {
    event(
        "tool_use",
        session,
        json!({
            "type": "tool",
            "tool": "loom_read",
            "callID": "call_1",
            "state": {"status": "completed", "output": output},
        }),
    )
}

/// A session that called a tool, then began a second message that continues
/// as `last` says — the run-up every one of the three endings shares.
fn run_up(session: &str, last: &[String]) -> String {
    let mut lines = vec![
        step_start(session),
        tool_use(session, "file contents"),
        step_finish(session, "tool-calls", tokens(500)),
        step_start(session),
    ];
    lines.extend(last.iter().cloned());
    lines.join("\n")
}

/// Ending 1 (the issue's four steps): the final message hit the length
/// ceiling — 31,999 reasoning tokens, 1 output token, and no text part.
fn length_cut(session: &str) -> String {
    let mut final_tokens = tokens(31_999);
    final_tokens["output"] = json!(1);
    run_up(session, &[step_finish(session, "length", final_tokens)])
}

/// Ending 2: the final message stopped on ordinary prose that carries no
/// outcome line at all.
fn ordinary_text(session: &str) -> String {
    let prose = "I could not finish: the worktree needs a rebase before the edit applies.";
    run_up(
        session,
        &[
            text(session, prose),
            step_finish(session, "stop", tokens(4_100)),
        ],
    )
}

/// Ending 3 (the issue's fifth step): the final message stopped on a text
/// event carrying the outcome line the parser refuses — `target=none`.
fn refused_line(session: &str) -> String {
    let line = "No eligible issue was found.\n\nLOOM_STEP_OUTCOME role=builder target=none \
                class=refused reason=no_eligible_issue";
    run_up(
        session,
        &[
            text(session, line),
            step_finish(session, "stop", tokens(900)),
        ],
    )
}

fn spans(region: &str, outcome: Option<(&str, u32)>) -> Vec<SpanRecord> {
    finish_spans(&TraceContext::root(true), window(), &attempts(region, outcome), &common())
}

/// The one finish span a single-session region yields.
fn one(region: &str, outcome: Option<(&str, u32)>) -> SpanRecord {
    let spans = spans(region, outcome);
    let [span] = spans.as_slice() else {
        panic!("one session, one span: {spans:?}")
    };
    span.clone()
}

fn attr<'a>(span: &'a SpanRecord, key: &str) -> Option<&'a str> {
    span.attributes.get(key).map(String::as_str)
}

/// A step log holding `body` for one Builder dispatch, as the registry finds
/// it: the per-item log with the dispatch's own header.
fn step_log(dir: &Path, body: &str) -> PathBuf {
    let log = dir.join("step-builder-42.log");
    std::fs::write(
        &log,
        format!(
            "\n==== loom-daemon dispatch: 2026-12-06T09:47:28Z sweep_id={SWEEP_ID} \
             item=42 step=builder ====\n{body}\n"
        ),
    )
    .unwrap();
    log
}

/// One Builder step's trace as the daemon hands it to the store: the
/// `loom.sweep` root its registry close writes for a clean exit that left no
/// line, and the finish spans under it.
fn step_trace(dir: &Path, body: &str) -> Vec<SpanRecord> {
    let log = step_log(dir, body);
    let line = read_outcome_line(&log, SWEEP_ID, StepRole::Builder, ITEM);
    let outcome = tick_outcome(StepRole::Builder, StepEnd::Exited(Some(0)), line.as_ref());
    // #13521: as the registry's close reads it — the run's own end, off the
    // same section the finish spans are built from.
    let length_capped = length_capped_in(&log, SWEEP_ID, Some("opencode"));
    let (result, mut close) = sweep_close(
        StepEnd::Exited(Some(0)),
        line.as_ref(),
        &outcome,
        StepRole::Builder,
        Some("opencode"),
        None,
        None,
        None,
        None,
        length_capped,
        None,
        None,
        None,
        None,
        None,
    );
    let failed = result == "failure";
    // The journal's own finish puts the result on the root beside the close.
    close.insert("loom.result".into(), result);
    let root = TraceContext::root(true);
    let root_span = SpanRecord {
        context: root.clone(),
        parent_span_id: None,
        name: SpanName::Sweep,
        started_at: window().0,
        ended_at: window().1,
        status: if failed {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        attributes: close,
        events: Vec::new(),
        links: Vec::new(),
    };
    let mut spans = vec![root_span];
    spans.extend(finish_spans(&root, window(), &attempts(body, BUILDER), &common()));
    spans
}

type WireSpan = serde_json::Value;

fn wire_attr(span: &WireSpan, key: &str) -> Option<String> {
    span["attributes"]
        .as_array()?
        .iter()
        .find(|kv| kv["key"] == key)
        .map(|kv| {
            kv["value"]["stringValue"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
}

/// The steps' traces on the OTLP wire: every span `build_traces_request`
/// exports for them, decoded back to JSON as a trace store receives it.
fn wire(dir: &Path, bodies: &[&str]) -> Vec<WireSpan> {
    use crate::observability::otlp::build_traces_request;
    use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use prost::Message;

    let envelopes = bodies
        .iter()
        .flat_map(|body| step_trace(dir, body))
        .map(|span| TelemetryEnvelope::new("host", TelemetryRecord::Span(span)))
        .collect::<Vec<_>>();
    let request = build_traces_request(&envelopes).unwrap();
    let wire = ExportTraceServiceRequest::decode(request.encode_to_vec().as_slice()).unwrap();
    serde_json::to_value(wire).unwrap()["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap()
        .clone()
}

// The issue's 24-hour query, on the wire: the OpenCode Builder roots that
// closed without a line, joined to the finish spans beneath each, grouped by
// the root's own class and the final message's finish reason and its word on
// the outcome line.
//
// ```sql
// SELECT s.`loom.failure_class`, f.`loom.finish.reason`, f.`loom.finish.outcome_line`,
//        f.`loom.finish.outcome_line_reject`, count()
// FROM spans s
// JOIN spans f ON f.parent_span_id = s.span_id AND f.name = 'loom.runtime.finish'
// WHERE s.name = 'loom.sweep'
//   AND s.`loom.failure_class` IN ('no-outcome-line', 'no-outcome-line-length-capped')
//   AND s.`loom.role` = 'builder' AND s.`loom.runtime` = 'opencode'
//   AND s.end_time_unix_nano > now() - INTERVAL 24 HOUR
// GROUP BY 1, 2, 3, 4
// ```
fn group_by_cause(dir: &Path, bodies: &[&str]) -> BTreeMap<String, usize> {
    let spans = wire(dir, bodies);
    let mut groups = BTreeMap::new();
    let roots = spans
        .iter()
        .filter(|span| {
            span["name"] == "loom.sweep"
                && matches!(
                    wire_attr(span, "loom.failure_class").as_deref(),
                    Some("no-outcome-line") | Some("no-outcome-line-length-capped")
                )
                && wire_attr(span, "loom.role").as_deref() == Some("builder")
                && wire_attr(span, "loom.runtime").as_deref() == Some("opencode")
        })
        .collect::<Vec<_>>();
    assert_eq!(roots.len(), bodies.len(), "every step closed without a line");
    for root in roots {
        let root_class = wire_attr(root, "loom.failure_class").unwrap_or_default();
        for child in spans.iter().filter(|span| {
            span["parentSpanId"] == root["spanId"] && span["name"] == "loom.runtime.finish"
        }) {
            let key = std::iter::once(root_class.clone())
                .chain(
                    [REASON, OUTCOME_LINE, OUTCOME_LINE_REJECT]
                        .into_iter()
                        .map(|key| wire_attr(child, key).unwrap_or_default()),
                )
                .collect::<Vec<_>>()
                .join("|");
            *groups.entry(key).or_insert(0) += 1;
        }
    }
    groups
}

/// The issue's evidence, as a trace query. Three OpenCode Builder steps
/// closed without a line. #13521: the length cut now closes under its own
/// root class, read off the step's own section at its end — a budget cut is
/// not a session that ended its turn without the line — so it splits from
/// the root alone. The other two still share `no-outcome-line`, and from the
/// finish spans alone they are two groups.
#[test]
fn the_three_no_outcome_line_endings_split_from_the_finish_spans_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();

    // Two length cuts are one population, under their own class.
    let alike = group_by_cause(path, &[&length_cut("ses_a"), &length_cut("ses_a")]);
    assert_eq!(
        alike,
        BTreeMap::from([("no-outcome-line-length-capped|length|none|".to_string(), 2)])
    );

    let groups = group_by_cause(
        path,
        &[
            &length_cut("ses_length"),
            &ordinary_text("ses_text"),
            &refused_line("ses_refused"),
        ],
    );
    assert_eq!(
        groups,
        BTreeMap::from([
            // A length cut: the ceiling ended the message before any text,
            // and the root says so.
            ("no-outcome-line-length-capped|length|none|".to_string(), 1),
            // Ordinary text: a `stop` final whose text carried no line.
            ("no-outcome-line|stop|none|".to_string(), 1),
            // The rejected line: the same `stop` final, told apart only by
            // what its text said — finish reason alone cannot do it.
            ("no-outcome-line|stop|rejected|target_not_number".to_string(), 1),
        ])
    );

    // Every root is still a failure with no outcome; only the length cut's
    // class differs, and no root attribute carries a finish fact.
    for span in wire(
        path,
        &[
            &length_cut("ses_length"),
            &ordinary_text("ses_text"),
            &refused_line("ses_refused"),
        ],
    )
    .into_iter()
    .filter(|span| span["name"] == "loom.sweep")
    {
        assert_eq!(wire_attr(&span, "loom.result").as_deref(), Some("failure"));
        assert_eq!(wire_attr(&span, "loom.step.outcome.class").as_deref(), Some("none"));
        assert!(wire_attr(&span, "loom.step.outcome.reason").is_none());
        let keys = span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kv| kv["key"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert!(!keys.iter().any(|key| key.starts_with("loom.finish")), "{keys:?}");
    }
}

/// #13521: the cap counts on the run's own last harness event, whatever
/// session it belongs to — not on the last session to first appear. An
/// earlier cut the run went on past, a final that stopped, an unfinished
/// session and a region naming no event are not a cap; a line after the
/// last event that is not a harness event is skipped.
#[test]
fn only_the_runs_last_event_decides_whether_it_was_a_cap() {
    assert!(run_ended_on_length_cap(&length_cut("ses")));
    assert!(!run_ended_on_length_cap(&ordinary_text("ses")));
    assert!(!run_ended_on_length_cap(&refused_line("ses")));
    // The session began a message and never finished one.
    assert!(!run_ended_on_length_cap(&[step_start("ses"), tool_use("ses", "x")].join("\n")));
    assert!(!run_ended_on_length_cap(""));
    assert!(!run_ended_on_length_cap("sweep-lease-renew: renewal loop exiting\n"));

    // A sub-session was cut, then the main session — which first appeared
    // earlier, so it is not the last attempt — went on and stopped: the run
    // ended its turn, so this is not a cap.
    let cut_then_stopped = [
        step_start("ses_main"),
        tool_use("ses_main", "x"),
        step_finish("ses_main", "tool-calls", tokens(500)),
        step_start("ses_sub"),
        step_finish("ses_sub", "length", tokens(31_999)),
        step_start("ses_main"),
        step_finish("ses_main", "stop", tokens(2_000)),
    ]
    .join("\n");
    assert!(!run_ended_on_length_cap(&cut_then_stopped));
    // The main session cut, then a sub-session stopped: still not a cap.
    let stopped_after_a_cut = [
        step_start("ses_main"),
        step_finish("ses_main", "length", tokens(31_999)),
        step_start("ses_sub"),
        step_finish("ses_sub", "stop", tokens(7)),
    ]
    .join("\n");
    assert!(!run_ended_on_length_cap(&stopped_after_a_cut));
    // A cut, then any later harness event: the run went on.
    assert!(!run_ended_on_length_cap(&format!(
        "{}\n{}",
        length_cut("ses"),
        tool_use("ses", "x")
    )));

    // The lease-renewal loop's own lines after the session's last event are
    // not harness events: the cap still reads, as on every fleet case.
    assert!(run_ended_on_length_cap(&format!(
        "{}\nsweep-lease-renew: renewal loop exiting\n\n",
        length_cut("ses")
    )));
    // The hyphenated spelling, and a reason on the event itself, read the same.
    assert!(run_ended_on_length_cap(
        r#"{"type":"step-finish","sessionID":"ses","part":{"type":"step-finish","reason":"length"}}"#
    ));
    assert!(run_ended_on_length_cap(
        r#"{"type":"step_finish","sessionID":"ses","reason":"length"}"#
    ));
}

/// The issue's second criterion: two attempts in one step and several
/// assistant messages in an attempt — each attempt's span reports its own
/// final message, not the step's last event and not a sum.
#[test]
fn each_attempt_reports_its_own_final_message() {
    // A sub-session runs between the first session's messages, and the first
    // session outlives it: the step's last event is not the second
    // attempt's.
    let region = [
        step_start("ses_main"),
        tool_use("ses_main", "x"),
        step_finish("ses_main", "tool-calls", tokens(500)),
        step_start("ses_main"),
        step_finish("ses_main", "stop", tokens(2_000)),
        step_start("ses_sub"),
        text("ses_sub", "sub-agent report"),
        step_finish("ses_sub", "stop", tokens(7)),
        step_start("ses_main"),
        step_finish("ses_main", "tool-calls", tokens(31_999)),
    ]
    .join("\n");
    let root = TraceContext::root(true);
    let spans = finish_spans(&root, window(), &attempts(&region, BUILDER), &common());

    assert_eq!(spans.len(), 2, "one span per session the region names");
    let [main, sub] = spans.as_slice() else {
        unreachable!()
    };
    // First-appearance order, so a reader can address each attempt.
    assert_eq!(attr(main, "loom.attempt"), Some("1"));
    assert_eq!(attr(sub, "loom.attempt"), Some("2"));
    // The main session's final is its own last message — the third, not the
    // sub-session's that followed the second.
    assert_eq!(attr(main, REASON), Some("tool-calls"));
    assert_eq!(attr(main, REASONING_TOKENS), Some("31999"));
    assert_eq!(attr(sub, REASON), Some("stop"));
    assert_eq!(attr(sub, REASONING_TOKENS), Some("7"));
    // Every span sits under the step's root, over the step's own window.
    for span in &spans {
        assert_eq!(attr(span, "loom.sweep_id"), Some(SWEEP_ID));
        assert_eq!(attr(span, "loom.runtime"), Some("opencode"));
        assert_eq!(attr(span, "loom.role"), Some("builder"));
        assert_eq!(span.name, SpanName::RuntimeFinish);
        assert_eq!(span.started_at, window().0);
        assert_eq!(span.ended_at, window().1);
        assert_eq!(span.parent_span_id, Some(root.span_id.clone()));
        assert_eq!(span.context.trace_id, root.trace_id);
    }
    assert_ne!(main.context.span_id, sub.context.span_id);
}

/// A missing final or a missing counter stays unknown (absent, never `0`);
/// a counter the harness reported as `0` is `0`.
#[test]
fn a_missing_final_or_counter_stays_unknown_and_a_reported_zero_stays_zero() {
    // The session began a message and never finished one: a missing final.
    let unfinished = one(&[step_start("ses"), tool_use("ses", "x")].join("\n"), BUILDER);
    assert_eq!(attr(&unfinished, REASON), None);
    assert_eq!(attr(&unfinished, REASONING_TOKENS), None);
    assert_eq!(attr(&unfinished, "loom.attempt"), Some("1"), "the attempt itself is known");

    let without = |tokens: &mut serde_json::Value, key: &str| {
        tokens.as_object_mut().unwrap().remove(key);
    };

    // A finished message whose event carried no reasoning counter.
    let mut no_reasoning = tokens(0);
    without(&mut no_reasoning, "reasoning");
    let uncounted = one(&step_finish("ses", "stop", no_reasoning), BUILDER);
    assert_eq!(attr(&uncounted, REASON), Some("stop"));
    assert_eq!(attr(&uncounted, REASONING_TOKENS), None, "a missing counter is unknown");

    // A finished message with no tokens object at all.
    let bare = one(
        &event("step_finish", "ses", json!({"type": "step-finish", "reason": "stop"})),
        BUILDER,
    );
    assert_eq!(attr(&bare, REASONING_TOKENS), None);

    // A finished message that named no reason: the final is known, its
    // reason is not.
    let reasonless = one(
        &event("step_finish", "ses", json!({"type": "step-finish", "tokens": tokens(3)})),
        BUILDER,
    );
    assert_eq!(attr(&reasonless, REASON), None);
    assert_eq!(attr(&reasonless, REASONING_TOKENS), Some("3"));

    // An earlier message's counter never stands in for the final's.
    let mut final_without = tokens(0);
    without(&mut final_without, "reasoning");
    let earlier = one(
        &[
            step_finish("ses", "tool-calls", tokens(500)),
            step_finish("ses", "stop", final_without),
        ]
        .join("\n"),
        BUILDER,
    );
    assert_eq!(attr(&earlier, REASON), Some("stop"));
    assert_eq!(attr(&earlier, REASONING_TOKENS), None);

    // An explicitly reported zero stays zero.
    let zero = one(&step_finish("ses", "stop", tokens(0)), BUILDER);
    assert_eq!(attr(&zero, REASONING_TOKENS), Some("0"));

    // A counter that is not a non-negative integer is not a reading.
    for (which, value) in [
        ("negative", json!(-1)),
        ("fractional", json!(1.5)),
        ("text", json!("31999")),
        ("null", serde_json::Value::Null),
    ] {
        let mut odd = tokens(0);
        odd["reasoning"] = value;
        let span = one(&step_finish("ses", "stop", odd), BUILDER);
        assert_eq!(attr(&span, REASONING_TOKENS), None, "{which}");
    }
}

/// Only the session's own text is its word on the outcome line. A tool
/// result quoting a line — a file, a log, another session's output — is not.
#[test]
fn only_the_sessions_own_text_counts_as_its_word_on_the_outcome_line() {
    let quoted = "LOOM_STEP_OUTCOME role=builder target=42 class=verdict reason=pr_opened";
    let region = [
        tool_use("ses", quoted),
        step_finish("ses", "stop", tokens(1)),
    ]
    .join("\n");
    let span = one(&region, BUILDER);
    assert_eq!(attr(&span, OUTCOME_LINE), Some("none"));
    assert_eq!(attr(&span, OUTCOME_LINE_REJECT), None);
}

/// An accepted line is the session's word whenever it wrote one, and the
/// attempt then agrees with the step's own parser; a session that wrote only
/// refused lines reports the check its last one failed.
#[test]
fn an_accepted_line_wins_and_agrees_with_the_steps_own_parser() {
    let dir = tempfile::tempdir().unwrap();
    let good = "LOOM_STEP_OUTCOME role=builder target=42 class=verdict reason=pr_opened";
    let template =
        "`LOOM_STEP_OUTCOME role=builder target=<n> class=<verdict|noop|refused|failed> \
                    reason=<token>`";
    let none = "LOOM_STEP_OUTCOME role=builder target=none class=refused reason=no_eligible_issue";

    // A template echo, then the real line.
    let echo_then_good = run_up(
        "ses",
        &[
            text("ses", template),
            step_finish("ses", "tool-calls", tokens(1)),
            step_start("ses"),
            text("ses", good),
            step_finish("ses", "stop", tokens(2)),
        ],
    );
    // The real line, then a later refused one: the step's parser still reads
    // the last line it accepts, and so does the attempt.
    let good_then_refused = run_up(
        "ses",
        &[
            text("ses", good),
            step_finish("ses", "stop", tokens(2)),
            step_start("ses"),
            text("ses", none),
            step_finish("ses", "stop", tokens(3)),
        ],
    );
    for body in [&echo_then_good, &good_then_refused] {
        let log = step_log(dir.path(), body);
        assert!(read_outcome_line(&log, SWEEP_ID, StepRole::Builder, ITEM).is_some());
        let span = one(body, BUILDER);
        assert_eq!(attr(&span, OUTCOME_LINE), Some("accepted"), "{body}");
        assert_eq!(attr(&span, OUTCOME_LINE_REJECT), None);
    }

    // Two refused lines: the last one's failed check is recorded.
    let twice_refused = run_up(
        "ses",
        &[
            text("ses", template),
            step_finish("ses", "tool-calls", tokens(1)),
            step_start("ses"),
            text("ses", none),
            step_finish("ses", "stop", tokens(2)),
        ],
    );
    let span = one(&twice_refused, BUILDER);
    assert_eq!(attr(&span, OUTCOME_LINE), Some("rejected"));
    assert_eq!(attr(&span, OUTCOME_LINE_REJECT), Some("target_not_number"));

    // Every refusal the parser makes is named.
    for (line, reject) in [
        ("LOOM_STEP_OUTCOME target=42 class=verdict", OutcomeLineReject::Role),
        ("LOOM_STEP_OUTCOME role=judge target=42 class=verdict", OutcomeLineReject::Role),
        ("LOOM_STEP_OUTCOME role=builder class=verdict", OutcomeLineReject::TargetMissing),
        (
            "LOOM_STEP_OUTCOME role=builder target=none class=verdict",
            OutcomeLineReject::TargetNotNumber,
        ),
        (
            "LOOM_STEP_OUTCOME role=builder target=7 class=verdict",
            OutcomeLineReject::TargetMismatch,
        ),
        ("LOOM_STEP_OUTCOME role=builder target=42", OutcomeLineReject::Class),
        (
            "LOOM_STEP_OUTCOME role=builder target=42 class=banana",
            OutcomeLineReject::Class,
        ),
    ] {
        let body = run_up("ses", &[text("ses", line), step_finish("ses", "stop", tokens(1))]);
        let log = step_log(dir.path(), &body);
        assert!(read_outcome_line(&log, SWEEP_ID, StepRole::Builder, ITEM).is_none(), "{line}");
        let span = one(&body, BUILDER);
        assert_eq!(attr(&span, OUTCOME_LINE), Some("rejected"), "{line}");
        assert_eq!(attr(&span, OUTCOME_LINE_REJECT), Some(reject.as_str()), "{line}");
    }
}

/// A step whose role writes no `LOOM_STEP_OUTCOME` line asks nothing about
/// one: no outcome-line attribute, whatever its text carries.
#[test]
fn a_step_with_no_outcome_line_contract_carries_no_outcome_line_attributes() {
    let span = one(&refused_line("ses"), None);
    assert_eq!(attr(&span, REASON), Some("stop"));
    assert!(!span
        .attributes
        .keys()
        .any(|key| key.starts_with("loom.finish.outcome_line")));
}

/// A finish reason is the harness's own bounded token, or `other` — never
/// free text, however the event spells it.
#[test]
fn a_finish_reason_is_the_harness_token_or_other_never_text() {
    let reason_of = |reason: serde_json::Value| {
        let body = event(
            "step_finish",
            "ses",
            json!({"type": "step-finish", "reason": reason, "tokens": tokens(1)}),
        );
        attr(&one(&body, None), REASON).map(str::to_owned)
    };
    assert_eq!(reason_of(json!("stop")).as_deref(), Some("stop"));
    assert_eq!(reason_of(json!("tool-calls")).as_deref(), Some("tool-calls"));
    assert_eq!(reason_of(json!("content-filter")).as_deref(), Some("content-filter"));
    assert_eq!(reason_of(json!("Content Filter")).as_deref(), Some("other"));
    assert_eq!(reason_of(json!("x".repeat(200))).as_deref(), Some("other"));
    assert_eq!(reason_of(json!("")).as_deref(), None, "an empty reason names none");
    assert_eq!(reason_of(json!(7)).as_deref(), None, "a number is not a reason");
    assert_eq!(reason_of(serde_json::Value::Null).as_deref(), None);
}

/// Nothing but counters and closed vocabularies reaches a span: no message
/// text, no session id, no tool output.
#[test]
fn no_message_text_reaches_a_span() {
    let body = run_up(
        "ses_private_identifier",
        &[
            tool_use("ses_private_identifier", "SECRET-output-of-a-tool"),
            text("ses_private_identifier", "SECRET the worktree needs a rebase"),
            step_finish("ses_private_identifier", "stop", tokens(12)),
        ],
    );
    let span = one(&body, BUILDER);
    let finish: BTreeMap<&str, &str> = span
        .attributes
        .iter()
        .filter(|(key, _)| key.starts_with("loom.finish.") || key.as_str() == "loom.attempt")
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    assert_eq!(
        finish,
        BTreeMap::from([
            ("loom.attempt", "1"),
            (REASON, "stop"),
            (REASONING_TOKENS, "12"),
            (OUTCOME_LINE, "none"),
        ])
    );
    for value in span.attributes.values() {
        assert!(!value.contains("SECRET"), "{value}");
        assert!(!value.contains("ses_private"), "{value}");
    }
    assert!(
        !span.context.span_id.as_str().contains("ses_private"),
        "the session id derives the span id and is never an attribute"
    );
}

/// The attempts are exactly the sessions the step's usage read selects
/// (`native_session_ids`), so a finish span and a usage row never disagree
/// about what ran.
#[test]
fn the_attempts_are_the_sessions_the_usage_reader_selects() {
    for body in [
        String::new(),
        "not json\n# LOOM_LAUNCH {\"runtime\":\"opencode\"}".to_string(),
        step_finish("ses_only", "stop", tokens(1)),
        [
            step_start("ses_b"),
            tool_use("ses_a", "x"),
            "{\"type\":\"text\",\"sessionID\":\"ses_b\",\"text\":\"LOOM_STEP_OUTCOME role=builder\"}"
                .to_string(),
        ]
        .join("\n"),
    ] {
        let mut named = crate::usage_source::native_session_ids(&body).opencode;
        named.sort_unstable();
        let mut mine = attempts(&body, BUILDER)
            .into_iter()
            .map(|attempt| attempt.session_id)
            .collect::<Vec<_>>();
        mine.sort_unstable();
        assert_eq!(mine, named, "{body}");
    }
    // Nothing legible names a session: no attempt, no span.
    assert!(spans("# LOOM_RUNTIME_RESOLVED runtime=opencode\n", BUILDER).is_empty());
}

/// The reader is lenient about the spelling, as every native-stream reader
/// here is: the hyphenated event type, and a `reason`, `tokens` or `text` on
/// the event itself read the same as the nested ones.
#[test]
fn the_hyphenated_event_type_and_flat_fields_read_the_same() {
    let region = [
        r#"{"type":"step-finish","sessionID":"ses","reason":"length","tokens":{"output":1,"reasoning":31999}}"#
            .to_string(),
        r#"{"type":"text","sessionID":"ses","text":"LOOM_STEP_OUTCOME role=builder target=none class=refused reason=no_eligible_issue"}"#
            .to_string(),
    ]
    .join("\n");
    let span = one(&region, BUILDER);
    assert_eq!(attr(&span, REASON), Some("length"));
    assert_eq!(attr(&span, REASONING_TOKENS), Some("31999"));
    assert_eq!(attr(&span, OUTCOME_LINE), Some("rejected"));
    assert_eq!(attr(&span, OUTCOME_LINE_REJECT), Some("target_not_number"));

    // Reasoning-token spellings the sibling readers accept.
    for key in ["reasoning", "reasoning_tokens", "reasoningTokens"] {
        let body = format!(
            r#"{{"type":"step_finish","sessionID":"ses","reason":"stop","tokens":{{"{key}":5}}}}"#
        );
        let span = one(&body, None);
        assert_eq!(attr(&span, REASONING_TOKENS), Some("5"), "{key}");
    }
}

/// Every attribute the span carries survives the export allowlist, and the
/// span name is the fixed one.
#[test]
fn every_finish_attribute_is_exportable() {
    assert_eq!(SpanName::RuntimeFinish.as_str(), "loom.runtime.finish");
    for key in KEYS {
        assert!(
            crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(key),
            "{key} is not on the export allowlist"
        );
    }
    let exported = one(&refused_line("ses"), BUILDER).bounded();
    for key in KEYS {
        assert!(exported.attributes.contains_key(*key), "{key} was dropped at export");
    }
}

/// The journal entry: one span per attempt under the step's root, written
/// once — a re-emit derives the same ids and appends nothing.
#[test]
fn journaling_writes_each_attempt_once_under_the_steps_root() {
    use crate::observability::lifecycle::RoleTrace;
    use crate::telemetry::trace::journal::Journal;
    use crate::telemetry::trace::store::TraceStore;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let store = TraceStore::new(&root);
    let saved = store.load_or_create(&root, SWEEP_ID).unwrap();
    let trace = RoleTrace {
        context: saved.context.clone(),
        execution: SWEEP_ID.to_string(),
        started_at: window().0,
        failure: None,
        judge: None,
    };
    let attempts = attempts(&refused_line("ses_a"), BUILDER);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(attempts[0].reasoning_tokens, Some(900));
    assert_eq!(
        attempts[0].outcome_line,
        Some(OutcomeLine::Rejected(OutcomeLineReject::TargetNotNumber))
    );
    assert_eq!(attempts[0].session_id, "ses_a");

    journal_step(&root, &trace, "builder", window().1, Some("opencode"), &attempts);
    journal_step(&root, &trace, "builder", window().1, Some("opencode"), &attempts);

    let journal = Journal::for_context(&store.path(&root, SWEEP_ID));
    let spans = journal
        .completed()
        .unwrap()
        .into_iter()
        .filter(|span| span.name == SpanName::RuntimeFinish)
        .collect::<Vec<_>>();
    let [span] = spans.as_slice() else {
        panic!("one finish span, however many re-emits: {spans:?}")
    };
    assert_eq!(span.context.trace_id, saved.context.trace_id);
    assert_eq!(span.parent_span_id, Some(saved.context.span_id.clone()));
    assert_eq!(attr(span, REASON), Some("stop"));
    assert_eq!(attr(span, "loom.sweep_id"), Some(SWEEP_ID));
    assert_eq!(attr(span, "loom.runtime"), Some("opencode"));
    assert_eq!(attr(span, "loom.role"), Some("builder"));
    assert_eq!(span.status, SpanStatus::Ok);
}
