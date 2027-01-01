#![allow(clippy::unwrap_used)]
use super::*;
use crate::telemetry::trace::{SpanName, SpanRecord, TraceAttributes, TraceContext};
use chrono::Utc;

fn span(context: TraceContext) -> SpanRecord {
    let now = Utc::now();
    SpanRecord {
        context,
        parent_span_id: None,
        name: SpanName::Sweep,
        started_at: now,
        ended_at: now,
        status: SpanStatus::Ok,
        attributes: TraceAttributes::new(),
        events: vec![],
        links: vec![],
    }
}

#[test]
fn trace_wire_has_hex_ids_and_preserves_parent_and_log_relationship() {
    let root = TraceContext::root(true);
    let child = root.child();
    let mut child_span = span(child.clone());
    child_span.name = SpanName::RoleAttempt;
    child_span.parent_span_id = Some(root.span_id.clone());
    let request = build_traces_request(&[
        TelemetryEnvelope::new("host", TelemetryRecord::Span(span(root.clone()))),
        TelemetryEnvelope::new("host", TelemetryRecord::Span(child_span)),
    ])
    .unwrap();
    let json = serde_json::to_value(&request).unwrap();
    let spans = &json["resourceSpans"][0]["scopeSpans"][0]["spans"];
    assert_eq!(spans[0]["traceId"], root.trace_id.as_str());
    assert_eq!(spans[1]["parentSpanId"], root.span_id.as_str());
    assert_eq!(spans[1]["spanId"], child.span_id.as_str());
    let mut log = TelemetryEnvelope::new(
        "host",
        TelemetryRecord::SweepStarted(crate::telemetry::SweepStartedRecord {
            story_points: None,
            repo: "test/fixture".into(),
            visibility: crate::telemetry::RepoVisibility::Private,
            issue: 18,
            sweep_id: "fixture".into(),
            started_at: Utc::now(),
            facts: Default::default(),
        }),
    );
    log.trace_context = Some(child.clone());
    let logs = super::super::mapping::build_logs_request(&[log]).unwrap();
    let log = &logs.resource_logs[0].scope_logs[0].log_records[0];
    assert_eq!(log.trace_id, root.trace_id.bytes());
    assert_eq!(log.span_id, child.span_id.bytes());
}

#[test]
fn unsampled_and_invalid_spans_are_not_fabricated() {
    let unsampled =
        TelemetryEnvelope::new("host", TelemetryRecord::Span(span(TraceContext::root(false))));
    assert!(build_traces_request(&[unsampled]).is_none());
    let mut invalid = span(TraceContext::root(true));
    invalid.parent_span_id = Some(invalid.context.span_id.clone());
    assert!(build_traces_request(&[TelemetryEnvelope::new(
        "host",
        TelemetryRecord::Span(invalid)
    )])
    .is_none());
}

#[test]
fn unrepresentable_timestamps_are_dropped_instead_of_rewritten_to_epoch() {
    for timestamp in ["1969-12-31T23:59:59Z", "9999-01-01T00:00:00Z"] {
        let mut invalid = span(TraceContext::root(true));
        invalid.started_at = timestamp.parse().unwrap();
        invalid.ended_at = invalid.started_at;
        assert!(invalid.validate().is_err());
        assert!(build_traces_request(&[TelemetryEnvelope::new(
            "host",
            TelemetryRecord::Span(invalid)
        )])
        .is_none());
    }
}

#[test]
fn traces_resource_carries_the_build_service_version() {
    let request = build_traces_request(&[TelemetryEnvelope::new(
        "host",
        TelemetryRecord::Span(span(TraceContext::root(true))),
    )])
    .unwrap();
    let json = serde_json::to_value(&request).unwrap();
    let attributes = json["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .unwrap();
    let version = attributes
        .iter()
        .find(|kv| kv["key"] == "service.version")
        .map(|kv| kv["value"]["stringValue"].clone());
    assert_eq!(version, Some(serde_json::json!(env!("CARGO_PKG_VERSION"))));
}

#[test]
fn ratification_counts_reconcile_on_the_otlp_wire_without_exporting_detail() {
    use crate::role_runner::ratification_lane::{
        tick_span, Key, KeyPost, TickOutcome, WithheldClass,
    };
    use prost::Message;

    let results = [
        vec![(
            731,
            vec![
                (
                    Key::Ee,
                    KeyPost::Withheld(
                        WithheldClass::VerdictInvalid,
                        "fixture private review".into(),
                    ),
                ),
                (Key::Market, KeyPost::Posted),
            ],
        )],
        vec![(
            732,
            vec![
                (Key::Ee, KeyPost::Posted),
                (
                    Key::Market,
                    KeyPost::Withheld(WithheldClass::PostFailed, "fixture raw error".into()),
                ),
            ],
        )],
        // #17687: a review written without a verdict is its own column.
        vec![(
            733,
            vec![(
                Key::Ee,
                KeyPost::Withheld(WithheldClass::NoVerdict, "fixture private why".into()),
            )],
        )],
        // #17855: a shed re-read is its own column, beside the refused post.
        vec![(
            734,
            vec![(
                Key::Market,
                KeyPost::Withheld(WithheldClass::ReadShed, "fixture private shed reason".into()),
            )],
        )],
    ];
    let root = std::path::Path::new("/fixture/private-prompt-path");
    let now = Utc::now();
    let times = [
        now,
        now + chrono::TimeDelta::seconds(1),
        now + chrono::TimeDelta::seconds(2),
        now + chrono::TimeDelta::seconds(3),
    ];
    let envelopes: Vec<_> = results
        .iter()
        .zip(times)
        .map(|(results, at)| {
            let tick = TickOutcome::from_run(results, 0);
            let record = tick_span(root, "step_dispatch", &tick, at);
            TelemetryEnvelope::new("host", TelemetryRecord::Span(record))
        })
        .collect();
    let request = build_traces_request(&envelopes).unwrap();
    let wire = request.encode_to_vec();
    let json =
        serde_json::to_value(ExportTraceServiceRequest::decode(wire.as_slice()).unwrap()).unwrap();
    let spans = json["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(spans.len(), 4);
    let mut nonzero = BTreeMap::new();
    for span in spans {
        assert_eq!(span["name"], "ratification_lane.tick");
        let attrs = span["attributes"].as_array().unwrap();
        let count = |key: &str| -> usize {
            attrs.iter().find(|kv| kv["key"] == key).unwrap()["value"]["stringValue"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap()
        };
        let mut posted = 0;
        let mut withheld = 0;
        for key in ["ee", "market"] {
            for class in [
                "posted",
                "pre_launch_failed",
                "invocation_failed",
                "output_missing",
                "verdict_invalid",
                "verdict_placeholder",
                "post_failed",
                "read_shed",
                "verdict_too_long",
                "no_verdict",
            ] {
                let count = count(&format!("loom.ratification.{key}.{class}"));
                if class == "posted" {
                    posted += count;
                } else {
                    withheld += count;
                }
                if count > 0 {
                    *nonzero.entry((key, class)).or_insert(0) += count;
                }
            }
        }
        assert_eq!(posted, count("loom.ratification.posted"));
        assert_eq!(withheld, count("loom.ratification.withheld"));
        // The attempt bound's counts travel the wire too (#15315).
        assert_eq!(count("loom.ratification.capped"), 0);
        assert_eq!(count("loom.ratification.deferred"), 0);
        // And what the tick read (#15864).
        assert_eq!(count("loom.ratification.settled"), 0);
        assert_eq!(count("loom.ratification.read"), 0);
        // And how many reviews a marker that landed meanwhile kept off the PR (#16859).
        assert_eq!(count("loom.ratification.superseded"), 0);
    }
    assert_eq!(
        nonzero,
        BTreeMap::from([
            (("ee", "verdict_invalid"), 1),
            (("ee", "posted"), 1),
            (("market", "post_failed"), 1),
            (("market", "posted"), 1),
            (("ee", "no_verdict"), 1),
            (("market", "read_shed"), 1),
        ])
    );
    let wire = json.to_string();
    for private in [
        "fixture private review",
        "fixture raw error",
        "fixture private why",
        "fixture private shed reason",
        "/fixture/private-prompt-path",
    ] {
        assert!(!wire.contains(private));
    }
    // #17687: the tick's `no_verdict` columns are in the gateway collector's
    // span allowlist too, or the store never sees them.
    let gateway = include_str!("../../../../../defaults/observability/collector/config.yaml");
    let span_allowlist = gateway
        .split("context: span\n")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .unwrap();
    for key in [
        "loom.ratification.ee.no_verdict",
        "loom.ratification.market.no_verdict",
        // #17855: the shed re-read's columns likewise.
        "loom.ratification.ee.read_shed",
        "loom.ratification.market.read_shed",
    ] {
        assert!(span_allowlist.contains(&format!("\"{key}\"")), "gateway drops {key}");
    }
}

/// #16859: the per-key `ratification_lane.key` span is the one that says
/// which PR was minted, so its repo, PR, head, key and outcome must survive
/// every allowlist between the lane and the store: the record's own bound,
/// the OTLP encoder and the gateway collector's span `keep_keys`.
#[test]
fn ratification_key_span_attributes_survive_export() {
    use crate::role_runner::ratification_lane::{key_span, Key};
    use prost::Message;

    let head = "f77c3176c53b1eb2eb87e0e8fa9ff5d987bf4f13";
    let record = key_span(
        "example-org/part-repo",
        810,
        &head.to_ascii_uppercase(),
        Key::Ee,
        "superseded",
        None,
        Utc::now(),
    );
    let expected = [
        ("loom.repo", "example-org/part-repo"),
        ("loom.pr_number", "810"),
        ("loom.head_sha", head),
        ("loom.ratification.key", "ee"),
        ("loom.ratification.outcome", "superseded"),
    ];
    for (key, value) in expected {
        assert_eq!(record.clone().bounded().attributes[key], value, "bounding lost {key}");
    }
    let request = build_traces_request(&[TelemetryEnvelope::new(
        "host",
        TelemetryRecord::Span(record),
    )])
    .unwrap();
    let wire = request.encode_to_vec();
    let json =
        serde_json::to_value(ExportTraceServiceRequest::decode(wire.as_slice()).unwrap()).unwrap();
    let span = &json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(span["name"], "ratification_lane.key");
    let attrs = span["attributes"].as_array().unwrap();
    for (key, value) in expected {
        assert!(
            attrs
                .iter()
                .any(|pair| pair["key"] == key && pair["value"]["stringValue"] == value),
            "OTLP lost {key}"
        );
    }
    let gateway = include_str!("../../../../../defaults/observability/collector/config.yaml");
    let span_allowlist = gateway
        .split("context: span\n")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .unwrap();
    for (key, _) in expected {
        assert!(span_allowlist.contains(&format!("\"{key}\"")), "gateway drops {key}");
    }
}

/// #17499: a dispatched key's `ratification_lane.key` span carries what its
/// rubric check found through every allowlist between the lane and the
/// store — the record's own bound, the OTLP encoder and the gateway
/// collector's span `keep_keys`: one class per outcome, the two blob SHAs
/// on a `mismatch` alone, never a failed read's reason, and nothing at all
/// for a key that was not dispatched.
#[test]
fn ratification_key_span_rubric_attributes_survive_export() {
    use crate::role_runner::ratification_dispatch::RubricFound;
    use crate::role_runner::ratification_lane::{
        key_span, Key, KEY_OUTCOME, KEY_RUBRIC, KEY_RUBRIC_CENTRAL_BLOB, KEY_RUBRIC_TARGET_BLOB,
    };
    use prost::Message;

    let head = "f77c3176c53b1eb2eb87e0e8fa9ff5d987bf4f13";
    let stale = "3".repeat(40);
    let central = "1".repeat(40);
    let blob_keys = [KEY_RUBRIC_TARGET_BLOB, KEY_RUBRIC_CENTRAL_BLOB];
    let gateway = include_str!("../../../../../defaults/observability/collector/config.yaml");
    let span_allowlist = gateway
        .split("context: span\n")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .unwrap();

    // The span for a key decided as `outcome` with `rubric` found, sent
    // down the wire: every `expected` pair survives the record's bound, the
    // OTLP encoder and the gateway allowlist, and no `absent` key is on
    // any of the three.
    let exported = |outcome: &'static str,
                    rubric: Option<&RubricFound>,
                    expected: &[(&str, &str)],
                    absent: &[&str]| {
        let record =
            key_span("example-org/part-repo", 810, head, Key::Ee, outcome, rubric, Utc::now());
        let request = build_traces_request(&[TelemetryEnvelope::new(
            "host",
            TelemetryRecord::Span(record.clone()),
        )])
        .unwrap();
        let json = serde_json::to_value(
            ExportTraceServiceRequest::decode(request.encode_to_vec().as_slice()).unwrap(),
        )
        .unwrap();
        let span = &json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "ratification_lane.key");
        let attrs = span["attributes"].as_array().unwrap();
        let bounded = record.bounded();
        for (key, value) in expected {
            assert_eq!(bounded.attributes[*key], *value, "bounding lost {key}");
            assert!(
                attrs
                    .iter()
                    .any(|pair| pair["key"] == *key && pair["value"]["stringValue"] == *value),
                "OTLP lost {key}"
            );
            assert!(span_allowlist.contains(&format!("\"{key}\"")), "gateway drops {key}");
        }
        for key in absent {
            assert!(!bounded.attributes.contains_key(*key), "the bound carries {key}");
            assert!(!attrs.iter().any(|pair| pair["key"] == *key), "the wire carries {key}");
        }
    };

    exported(
        "posted",
        Some(&RubricFound::Mismatch {
            target_blob: stale.clone(),
            central_blob: central.clone(),
        }),
        &[
            (KEY_OUTCOME, "posted"),
            (KEY_RUBRIC, "mismatch"),
            (KEY_RUBRIC_TARGET_BLOB, stale.as_str()),
            (KEY_RUBRIC_CENTRAL_BLOB, central.as_str()),
        ],
        &[],
    );
    exported("posted", Some(&RubricFound::Match), &[(KEY_RUBRIC, "match")], &blob_keys);
    exported("posted", Some(&RubricFound::Absent), &[(KEY_RUBRIC, "absent")], &blob_keys);
    // A failed comparison is its class alone: the reason never leaves.
    exported(
        "invocation_failed",
        Some(&RubricFound::Failed("fixture shed reason".into())),
        &[(KEY_OUTCOME, "invocation_failed"), (KEY_RUBRIC, "failed")],
        &blob_keys,
    );
    // A key not dispatched carries no rubric attribute, not even a class.
    exported(
        "capped",
        None,
        &[(KEY_OUTCOME, "capped")],
        &[KEY_RUBRIC, KEY_RUBRIC_TARGET_BLOB, KEY_RUBRIC_CENTRAL_BLOB],
    );
}

/// #18088: what the parser saw in a `no_verdict` review, and where the output
/// is, reach the store past the record's bound, the OTLP encoder and the
/// gateway collector's span `keep_keys` — and the review's words do not.
#[test]
fn ratification_no_verdict_attributes_survive_export() {
    use crate::role_runner::ratification_dispatch::{Dispatched, SessionRef};
    use crate::role_runner::ratification_lane::key_session::{KeySession, KEY_CAUSE, KEY_WALL_MS};
    use crate::role_runner::ratification_lane::no_verdict::{
        KEY_DIAGNOSTIC, KEY_EXECUTION, KEY_LOG_ANCHOR, KEY_REVIEW_LINES,
    };
    use crate::role_runner::ratification_lane::{key_span, Key, KeyPost, WithheldClass};
    use prost::Message;

    let head = "f77c3176c53b1eb2eb87e0e8fa9ff5d987bf4f13";
    let execution = "role-ratification-market-2026-12-29T23:00:00.123456789Z";
    let anchor = "2026-12-29T23:00:00.200Z";
    let dispatched = Dispatched {
        market_output: Some("## Market-key review: b\nSENTINEL-18088\n".into()),
        market_session: Some(SessionRef {
            execution: Some(execution.into()),
            log_anchor: Some(anchor.into()),
            wall_ms: Some(31_000),
        }),
        ..Dispatched::default()
    };
    let gateway = include_str!("../../../../../defaults/observability/collector/config.yaml");
    let span_allowlist = gateway
        .split("context: span\n")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .unwrap();

    let mut record =
        key_span("example-org/part-repo", 810, head, Key::Market, "no_verdict", None, Utc::now());
    let post = KeyPost::Withheld(WithheldClass::NoVerdict, "fixture".into());
    KeySession::of(Key::Market, &post, &dispatched).stamp(&mut record.attributes);
    let request = build_traces_request(&[TelemetryEnvelope::new(
        "host",
        TelemetryRecord::Span(record),
    )])
    .unwrap();
    let json = serde_json::to_value(
        ExportTraceServiceRequest::decode(request.encode_to_vec().as_slice()).unwrap(),
    )
    .unwrap();
    let attrs = json["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["attributes"]
        .as_array()
        .unwrap();
    for (key, value) in [
        (KEY_DIAGNOSTIC, "verdict_line_missing"),
        (KEY_REVIEW_LINES, "2"),
        (KEY_EXECUTION, execution),
        (KEY_LOG_ANCHOR, anchor),
        (KEY_CAUSE, "verdict_line_missing"),
        (KEY_WALL_MS, "31000"),
    ] {
        assert!(
            attrs
                .iter()
                .any(|pair| pair["key"] == key && pair["value"]["stringValue"] == value),
            "OTLP lost {key}: {attrs:?}"
        );
        assert!(span_allowlist.contains(&format!("\"{key}\"")), "gateway drops {key}");
    }
    assert!(!json.to_string().contains("SENTINEL-18088"), "{json}");
}

/// #15329: each failed post the attempt bound counts is one
/// `ratification_lane.post_failed` span, so it must reach the store under
/// that name — the one a per-failure query filters on — with the repo, PR,
/// head and key that say which post was lost.
#[test]
fn ratification_post_failed_span_reaches_the_wire_under_its_own_name() {
    use crate::role_runner::ratification_lane::{post_failed_span, Key};
    use prost::Message;

    let head = "f77c3176c53b1eb2eb87e0e8fa9ff5d987bf4f13";
    let record = post_failed_span(
        "example-org/part-repo",
        810,
        &head.to_ascii_uppercase(),
        Key::Market,
        Utc::now(),
    );
    let request = build_traces_request(&[TelemetryEnvelope::new(
        "host",
        TelemetryRecord::Span(record),
    )])
    .unwrap();
    let wire = request.encode_to_vec();
    let json =
        serde_json::to_value(ExportTraceServiceRequest::decode(wire.as_slice()).unwrap()).unwrap();
    let span = &json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(span["name"], "ratification_lane.post_failed");
    let attrs = span["attributes"].as_array().unwrap();
    for (key, value) in [
        ("loom.repo", "example-org/part-repo"),
        ("loom.pr_number", "810"),
        ("loom.head_sha", head),
        ("loom.ratification.key", "market"),
        ("loom.ratification.outcome", "post_failed"),
    ] {
        assert!(
            attrs
                .iter()
                .any(|pair| pair["key"] == key && pair["value"]["stringValue"] == value),
            "OTLP lost {key}"
        );
    }
}

/// #17492: the per-PR `ratification_lane.select` span is the record of
/// which PRs a pass passed over and why, so its repo, PR, head, decision
/// and reason must survive every allowlist between the lane and the store —
/// the record's own bound, the OTLP encoder and the gateway collector's
/// span `keep_keys` — while the report-only detail beside them (a file
/// path, a read failure's text, a builder session id) never reaches the
/// wire at all.
#[test]
fn ratification_select_span_attributes_survive_export_and_detail_stays_home() {
    use crate::role_runner::ratification_lane::{
        decision_span, Decision, Key, Outcome, Unread, KEY_DECISION, KEY_DECISION_REASON,
    };
    use prost::Message;

    let head = "f77c3176c53b1eb2eb87e0e8fa9ff5d987bf4f13";
    let decision = |pr: u64, outcome: Outcome, settled: bool| Decision {
        pr,
        head_sha: head.to_ascii_uppercase(),
        outcome,
        settled,
        files: vec!["spec/decision-records/DR-0001-target-spec.md".into()],
        why: "exit 1: HTTP 404".into(),
    };
    let cases = [
        (
            decision(
                810,
                Outcome::Eligible {
                    missing: vec![Key::Ee, Key::Market],
                    lifted: vec![],
                },
                false,
            ),
            "eligible",
            None,
        ),
        (decision(811, Outcome::Clear, false), "clear", None),
        (decision(812, Outcome::Clear, true), "clear", Some("settled")),
        (decision(813, Outcome::Complete, true), "complete", Some("settled")),
        (decision(814, Outcome::Complete, false), "complete", Some("marked")),
        (
            decision(815, Outcome::Unreadable(Unread::Content), false),
            "unreadable",
            Some("content"),
        ),
        (
            Decision {
                outcome: Outcome::Refused {
                    session: "step-builder-9-1".into(),
                },
                ..decision(816, Outcome::Clear, false)
            },
            "refused",
            Some("builder_session"),
        ),
        (decision(817, Outcome::Reserved, false), "reserved", None),
        (
            decision(
                818,
                Outcome::Eligible {
                    missing: vec![Key::Ee],
                    lifted: vec![Key::Ee],
                },
                false,
            ),
            "eligible",
            Some("operator_request"),
        ),
        (
            decision(819, Outcome::Unreadable(Unread::Requests), false),
            "unreadable",
            Some("request_comments"),
        ),
    ];
    let records: Vec<_> = cases
        .iter()
        .map(|(d, _, _)| decision_span("example-org/part-repo", d, Utc::now()))
        .collect();
    // The daemon's own bound keeps every attribute of every case.
    for (record, (_, token, reason)) in records.iter().zip(&cases) {
        let bounded = record.clone().bounded();
        assert_eq!(bounded.attributes[KEY_DECISION], *token);
        assert_eq!(
            bounded
                .attributes
                .get(KEY_DECISION_REASON)
                .map(String::as_str),
            *reason,
            "{token}"
        );
        assert_eq!(bounded.attributes["loom.repo"], "example-org/part-repo");
        assert_eq!(bounded.attributes["loom.head_sha"], head);
    }
    let request = build_traces_request(
        &records
            .iter()
            .cloned()
            .map(|record| TelemetryEnvelope::new("host", TelemetryRecord::Span(record)))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let wire = request.encode_to_vec();
    let json =
        serde_json::to_value(ExportTraceServiceRequest::decode(wire.as_slice()).unwrap()).unwrap();
    let spans = json["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(spans.len(), cases.len());
    for (pr, token, reason) in cases.iter().map(|(d, t, r)| (d.pr, *t, *r)) {
        let pr_text = pr.to_string();
        let span = spans
            .iter()
            .find(|s| {
                s["attributes"].as_array().unwrap().iter().any(|pair| {
                    pair["key"] == "loom.pr_number" && pair["value"]["stringValue"] == pr_text
                })
            })
            .unwrap_or_else(|| panic!("no span for PR {pr}"));
        assert_eq!(span["name"], "ratification_lane.select");
        let attrs = span["attributes"].as_array().unwrap();
        let get = |key: &str| {
            attrs
                .iter()
                .find(|pair| pair["key"] == key)
                .map(|pair| pair["value"]["stringValue"].as_str().unwrap().to_string())
        };
        assert_eq!(get("loom.repo").as_deref(), Some("example-org/part-repo"));
        assert_eq!(get("loom.head_sha").as_deref(), Some(head));
        assert_eq!(get(KEY_DECISION).as_deref(), Some(token));
        assert_eq!(get(KEY_DECISION_REASON).as_deref(), reason, "{token}");
    }
    let gateway = include_str!("../../../../../defaults/observability/collector/config.yaml");
    let span_allowlist = gateway
        .split("context: span\n")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .unwrap();
    for key in [KEY_DECISION, KEY_DECISION_REASON] {
        assert!(span_allowlist.contains(&format!("\"{key}\"")), "gateway drops {key}");
    }
    // The report-only detail beside the decision is not telemetry.
    let wire = json.to_string();
    for private in ["decision-records", "HTTP 404", "step-builder-9-1"] {
        assert!(!wire.contains(private), "the wire carries {private}");
    }
}

/// #9985: an `invoke github` span reaches the OTLP wire with its fixed name,
/// derived IDs, every `github.*` attribute and `service.name=loom-daemon`.
#[test]
fn invoke_github_spans_export_with_deterministic_ids_and_service_name() {
    use crate::gh_invocation::telemetry::{InvocationSpan, Outcome, SPAN_ATTRIBUTE_KEYS};
    use crate::gh_invocation::ParentContext;
    use crate::gh_invocation::{AccessIntent, GhBinSource, GhInvocation, GhTarget, Operation};
    let parent = TraceContext::derived("sweep", &["acme/widgets", "sweep-issue-9-1"]);
    // #10752: `github.number` only on a write whose argv names an issue/PR.
    let inv = GhInvocation::new(
        Operation::new("api.graphql"),
        AccessIntent::Write,
        GhTarget::repo("acme/widgets").unwrap(),
        std::time::Duration::from_secs(5),
    )
    .args(["api", "repos/acme/widgets/issues/9/labels"])
    .parent(ParentContext::Parent(parent.clone()));
    let at = Utc::now();
    let open = InvocationSpan::open_at(&inv, at, "42.0".into());
    let cred = crate::gh_invocation::accounting::cred_of_with(None, false);
    let billing = crate::gh_invocation::billing::Billing::sent(
        Some(200),
        "",
        Some(1),
        crate::gh_invocation::billing::BillingClass::Ok,
        "graphql",
        &cred,
        "writer",
    )
    .with_repo(Some("acme/widgets"));
    let record = open.record(&inv, GhBinSource::Path, Outcome::Ok, Some(0), at, &billing);
    let again = InvocationSpan::open_at(&inv, at, "42.0".into());
    assert_eq!(open.context, again.context, "IDs recompute from the span's facts");

    let request = build_traces_request(&[TelemetryEnvelope::new(
        "host",
        TelemetryRecord::Span(record),
    )])
    .unwrap();
    let json = serde_json::to_value(&request).unwrap();
    let resource = json["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .unwrap();
    assert!(resource
        .iter()
        .any(|kv| kv["key"] == "service.name" && kv["value"]["stringValue"] == "loom-daemon"));
    let span = &json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(span["name"], "invoke github");
    assert_eq!(span["traceId"], parent.trace_id.as_str());
    assert_eq!(span["parentSpanId"], parent.span_id.as_str());
    assert_eq!(span["spanId"], open.context.span_id.as_str());
    let keys: Vec<_> = span["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kv| kv["key"].as_str().unwrap().to_string())
        .collect();
    for key in SPAN_ATTRIBUTE_KEYS {
        if crate::gh_invocation::telemetry::OPTIONAL_SPAN_ATTRIBUTE_KEYS.contains(key) {
            continue;
        }
        assert!(keys.iter().any(|k| k == key), "exported span lacks {key}");
    }
}

/// #10640: a failed span's one-line reason is the OTLP status message, not
/// an exported attribute; an `Ok`/`Unset` span exports no message even when
/// the attribute is present.
#[test]
fn the_status_message_attribute_becomes_the_error_status_message() {
    let mut failed = span(TraceContext::root(true));
    failed.status = SpanStatus::Error;
    failed
        .attributes
        .insert("loom.failure_class".into(), "exit-1".into());
    failed
        .attributes
        .insert(STATUS_MESSAGE.into(), "role child exited with code 1".into());
    let mut ok = failed.clone();
    ok.context = TraceContext::root(true);
    ok.status = SpanStatus::Ok;
    let request = build_traces_request(&[
        TelemetryEnvelope::new("host", TelemetryRecord::Span(failed)),
        TelemetryEnvelope::new("host", TelemetryRecord::Span(ok)),
    ])
    .unwrap();
    let spans = &request.resource_spans[0].scope_spans[0].spans;
    let status = spans[0].status.as_ref().unwrap();
    assert_eq!(status.code, 2);
    assert_eq!(status.message, "role child exited with code 1");
    assert!(spans[0]
        .attributes
        .iter()
        .any(|kv| kv.key == "loom.failure_class"));
    for span in spans {
        assert!(
            span.attributes.iter().all(|kv| kv.key != STATUS_MESSAGE),
            "the description is not also exported as an attribute"
        );
    }
    assert_eq!(spans[1].status.as_ref().unwrap().message, "", "no description off Error");
}

#[cfg(unix)]
#[test]
fn worker_preflight_fixture_process() {
    let Ok(profile) = std::env::var("LOOM_TEST_REJECTION_PROFILE") else {
        return;
    };
    crate::worker_spawn::cli(crate::worker_spawn::WorkerArgs {
        scripts_dir: None,
        args: ["-p", "fixture", "--profile", &profile]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
    })
    .unwrap();
}

#[cfg(unix)]
#[test]
fn launch_preflight_report_survives_the_journal_and_export_without_trusting_the_log() {
    use crate::observability::lifecycle;
    use crate::telemetry::trace::{journal::Journal, store::TraceStore};
    use crate::worker_spawn::rejection::Receiver;
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let pool = root.join(".loom/api-keys/fixture");
    fs::create_dir_all(&pool).unwrap();
    fs::write(pool.join("disabled.env"), "LOOM_FIXTURE_PREFLIGHT_KEY=inert-fixture-key\n").unwrap();
    fs::write(pool.join(".disabled"), "disabled\n").unwrap();
    fs::write(
        root.join(".loom/config.json"),
        r#"{
            "observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"},
            "runtimes":{"modelProfiles":{
                "blocked":{"model":"fixture-model","providers":{"opencode":"fixture"},
                    "credentialEnv":"LOOM_FIXTURE_PREFLIGHT_KEY","credentialPool":"fixture",
                    "credentialTargets":{"opencode":"LOOM_FIXTURE_HARNESS_KEY"}},
                "started":{"model":"fixture-model","providers":{"opencode":"fixture"}}
            }}
        }"#,
    )
    .unwrap();
    let harness = root.join("fake-opencode");
    fs::write(
        &harness,
        r#"#!/bin/sh
if [ "${1:-}" = --version ]; then
    echo 1.18.31
    exit 0
fi
test -z "${LOOM_LAUNCH_REJECTION_FD+x}" || exit 1
echo 'provider mentions sweep_id=older in an ordinary message'
echo '# LOOM_LAUNCH_REJECTED code=78 stage=credential'
exit 78
"#,
    )
    .unwrap();
    fs::set_permissions(&harness, fs::Permissions::from_mode(0o700)).unwrap();

    let log_path = root.join("shared.log");
    let attempt = |id: &str, profile: &str| {
        let span = lifecycle::begin(root, id, SpanName::Sweep, TraceAttributes::new()).unwrap();
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        writeln!(log, "==== loom-daemon dispatch: t sweep_id={id} item=7 step=builder ====")
            .unwrap();
        let mut worker = Command::new(std::env::current_exe().unwrap());
        worker
            .args([
                "--exact",
                "observability::otlp::traces::tests::worker_preflight_fixture_process",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("LOOM_WORKSPACE", root)
            .env("LOOM_RUNTIME", "opencode")
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_SHARED_API_KEYS_DIR", "")
            .env("LOOM_OPENCODE_BIN", &harness)
            .env("LOOM_TEST_REJECTION_PROFILE", profile)
            .current_dir(root)
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        span.command(&mut worker);
        let receiver = Receiver::prepare(&mut worker, true).unwrap();
        assert_eq!(
            worker.status().unwrap().code(),
            Some(78),
            "{}",
            fs::read_to_string(&log_path).unwrap()
        );
        receiver
    };

    let older = attempt("older", "started");
    let current = attempt("current", "blocked");
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("# LOOM_CLI_START runtime=opencode"));
    assert!(log.contains("provider mentions sweep_id=older"));
    assert_eq!(
        log.matches("# LOOM_LAUNCH_REJECTED code=78 stage=credential")
            .count(),
        2
    );
    assert_eq!(older.reason(), None, "the started child and reused log have no authority");
    assert_eq!(current.reason(), Some("preflight_credential"));

    let journal = Journal::for_context(&TraceStore::new(root).path(root, "current"));
    let completed = journal.completed().unwrap();
    let record = completed
        .into_iter()
        .find(|s| s.name == SpanName::RuntimePreflight)
        .unwrap();
    assert_eq!(record.status, SpanStatus::Error);
    let expected = [
        ("loom.admission.stage", "credential"),
        ("loom.launch.runtime", "opencode"),
        ("loom.launch.source", "global-environment"),
    ];
    let payload = serde_json::to_value(
        build_traces_request(&[TelemetryEnvelope::new(
            "fixture-host",
            TelemetryRecord::Span(record.clone()),
        )])
        .unwrap(),
    )
    .unwrap();
    let exported = payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["attributes"]
        .as_array()
        .unwrap();
    let gateway = include_str!("../../../../../defaults/observability/collector/config.yaml");
    let span_allowlist = gateway
        .split("context: span\n")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .unwrap();
    for (key, value) in expected {
        assert_eq!(record.attributes[key], value, "durable journal lost {key}");
        assert!(
            exported
                .iter()
                .any(|pair| pair["key"] == key && pair["value"]["stringValue"] == value),
            "OTLP lost {key}"
        );
        assert!(span_allowlist.contains(&format!("\"{key}\"")), "gateway drops {key}");
    }
    assert!(!payload.to_string().contains("inert-fixture-key"));
    assert!(!payload.to_string().contains("provider mentions"));
}

/// The collector's span-context `keep_keys` line: the one `transform/privacy`
/// statement that follows `context: span`.
fn gateway_span_keep_keys() -> &'static str {
    let gateway = include_str!("../../../../../defaults/observability/collector/config.yaml");
    gateway
        .split("context: span\n")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .unwrap()
}

/// #16734: a failed Builder's close is exported with the exit code its class
/// was derived from — an observed exit 1 reads `1` beside `exit-1` — and
/// every span attribute is a **string**, so a backend reads
/// `attributes_string['loom.exit_code']`. An exit whose status was not
/// observed exports no code at all: absent is unknown, never `0`.
#[test]
fn an_observed_exit_1_is_exported_as_1_beside_its_class_and_an_unobserved_one_has_no_code() {
    use crate::observability::lifecycle::{EXIT_CODE, FAILURE_CLASS};
    use crate::sweep_registry::step_spawn::capture::StepEnd;
    use crate::sweep_registry::step_spawn::span::step_failure;
    use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
    let close = |end| {
        let mut record = span(TraceContext::root(true));
        record.status = SpanStatus::Error;
        record.attributes = step_failure(end, None, None, false, None).attributes();
        record
    };
    let observed = close(StepEnd::Exited(Some(1)));
    let unobserved = close(StepEnd::Exited(None));
    assert_eq!(observed.attributes[FAILURE_CLASS], "exit-1");
    assert_eq!(
        observed.attributes[EXIT_CODE], "1",
        "the code is the status the class was derived from"
    );
    assert!(!unobserved.attributes.contains_key(EXIT_CODE));

    let request = build_traces_request(&[
        TelemetryEnvelope::new("host", TelemetryRecord::Span(observed)),
        TelemetryEnvelope::new("host", TelemetryRecord::Span(unobserved)),
    ])
    .unwrap();
    let spans = &request.resource_spans[0].scope_spans[0].spans;
    let exported = |i: usize, key: &str| {
        spans[i]
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref())
            .and_then(|value| value.value.as_ref())
            .cloned()
    };
    let string = |s: &str| Some(Any::StringValue(s.to_owned()));
    assert_eq!(exported(0, EXIT_CODE), string("1"));
    assert_eq!(exported(0, FAILURE_CLASS), string("exit-1"));
    assert_eq!(exported(1, EXIT_CODE), None);
    assert_eq!(exported(1, FAILURE_CLASS), string("exit-unobserved"));
}

/// #16734: every attribute a failure close adds survives the daemon's export
/// allowlist and is named on the collector's span `keep_keys`, so the class,
/// the code, the category and the artifact facts reach the backend together.
#[test]
fn the_gateway_keeps_every_failure_close_attribute() {
    use crate::observability::lifecycle::{EXIT_CODE, FAILURE_CLASS};
    use crate::telemetry::trace::journal::role_model::{EFFORT, MODEL};
    let keep = gateway_span_keep_keys();
    for key in crate::sweep_registry::step_spawn::failure_facts::KEYS
        .iter()
        .chain(crate::sweep_registry::step_spawn::failure_facts::USAGE_CLOSE_KEYS.iter())
        .chain([FAILURE_CLASS, EXIT_CODE, MODEL, EFFORT].iter())
    {
        let mut record = span(TraceContext::root(true));
        record.attributes.insert((*key).to_owned(), "1".to_owned());
        assert_eq!(record.bounded().attributes.len(), 1, "daemon export allowlist drops {key}");
        assert!(keep.contains(&format!("\"{key}\"")), "gateway drops {key}");
    }
}
