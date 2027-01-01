//! What the grant's lifecycle spans carry once OTLP has encoded them (#18081).
//! The gateway allowlist is checked by
//! `observability::ops::tests::gateway_collector_keeps_every_ops_label_and_span_attribute`.

use std::collections::BTreeMap;

use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyValue;

use super::*;
use crate::observability::ops::capture::capture;
use crate::observability::otlp::build_traces_request;
use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};

const SCOPE: &str = "the bias relay only";
const PARK: &str =
    r#"<!-- loom:park by=human at=2026-12-24T00:00:00Z reason="after the tapeout" -->"#;

/// One exported span.
struct Exported {
    name: String,
    attributes: BTreeMap<String, String>,
}

impl Exported {
    fn get(&self, key: &str) -> Option<&str> {
        self.attributes.get(key).map(String::as_str)
    }
}

/// The spans `f` emits, as the OTLP request carries them. Each also gets two
/// attributes no allowlist names, which the export must drop.
fn exported(f: impl FnOnce()) -> Vec<Exported> {
    let ((), captured) = capture(f);
    let envelopes: Vec<_> = captured
        .spans
        .into_iter()
        .map(|mut span| {
            for key in ["loom.doctor_grant.scope", "unrelated.key"] {
                span.attributes.insert(key.to_string(), SCOPE.to_string());
            }
            TelemetryEnvelope::new("host", TelemetryRecord::Span(span))
        })
        .collect();
    let Some(request) = build_traces_request(&envelopes) else {
        return Vec::new();
    };
    request
        .resource_spans
        .into_iter()
        .flat_map(|r| r.scope_spans)
        .flat_map(|s| s.spans)
        .map(|span| {
            let status = span.status.unwrap_or_default();
            assert_eq!((status.code, status.message.as_str()), (1, ""), "OK, no message");
            let attributes = span
                .attributes
                .into_iter()
                .filter_map(|kv| match kv.value?.value? {
                    AnyValue::StringValue(value) => Some((kv.key, value)),
                    _ => None,
                })
                .collect::<BTreeMap<_, _>>();
            assert!(!attributes.values().any(|v| v.contains(SCOPE)), "{attributes:?}");
            assert!(!attributes.contains_key("unrelated.key"), "{attributes:?}");
            Exported {
                name: span.name,
                attributes,
            }
        })
        .collect()
}

/// The markers a gather reads off `thread`, unbound, as [`tick`] gets them.
fn markers_of(slug: &str, thread: Vec<Value>) -> PullMarkers {
    let p = policy();
    let trusted = TrustedComments::filtered(&p, thread);
    PullMarkers::from_trusted_bounded(&trusted, slug, 21, 5).with_cycle_grant(
        &trusted,
        &p,
        &format!("{slug}#21"),
    )
}

/// Assert the keys every grant span carries.
fn assert_grant(span: &Exported, slug: &str, id: u64, transition: &str, cap: &str) {
    let id = id.to_string();
    let chars = SCOPE.chars().count().to_string();
    assert_eq!(span.name, format!("doctor_grant.{transition}"));
    for (key, value) in [
        ("loom.doctor_grant.id", id.as_str()),
        ("loom.doctor_grant.transition", transition),
        ("loom.doctor_grant.cap", cap),
        ("loom.doctor_grant.scope_chars", chars.as_str()),
        ("loom.repo", slug),
        ("loom.pr_number", "21"),
        ("loom.head_sha", H1),
    ] {
        assert_eq!(span.get(key), Some(value), "{transition}: {key}");
    }
}

#[test]
fn issued_consumed_and_expired_spans_export_their_attributes() {
    let slug = "grant-export/lifecycle";
    let m = markers_of(slug, FakeForge::capped(H1).thread);
    let spans = exported(|| {
        observe(slug, 21, &m, Some(H1));
        note_consumed(slug, 21, &grant(3, H1));
    });
    assert_eq!(spans.len(), 2);
    assert_grant(&spans[0], slug, 3, "issued", "doctor_cycle_cap");
    assert_grant(&spans[1], slug, 3, "consumed", "consumed");
    for span in &spans {
        assert_eq!(span.get("loom.doctor_grant.refusal"), None);
        assert_eq!(span.get("loom.doctor_grant.expiry"), None);
    }

    // A newer operator grant replaces the standing one.
    let slug = "grant-export/superseded";
    let mut thread = FakeForge::capped(H1).thread;
    thread.push(grant_record(100, H1));
    let m = markers_of(slug, thread);
    // No head: supersession needs none, the standing grant stays undecided.
    let spans = exported(|| observe(slug, 21, &m, None));
    assert_eq!(spans.len(), 1);
    assert_grant(&spans[0], slug, 3, "expired", "doctor_cycle_cap");
    assert_eq!(spans[0].get("loom.doctor_grant.expiry"), Some("superseded"));
    assert_eq!(spans[0].get("loom.doctor_grant.refusal"), None);

    let slug = "grant-export/moved";
    let m = markers_of(slug, FakeForge::capped(H1).thread);
    assert!(exported(|| observe(slug, 21, &m, None)).is_empty());
    assert!(exported(|| observe(slug, 21, &m, Some("2222222"))).is_empty());
    let spans = exported(|| observe(slug, 21, &m, Some(H2)));
    assert_eq!(spans.len(), 1);
    assert_grant(&spans[0], slug, 3, "expired", "doctor_cycle_cap");
    assert_eq!(spans[0].get("loom.doctor_grant.expiry"), Some("head_moved"));
    assert_eq!(spans[0].get("loom.doctor_grant.refusal"), None);
}

/// Report `row` twice and return the refusals exported, after checking that
/// the draw refuses the same PR.
fn refusals(slug: &str, m: &PullMarkers, row: &RestIssue, expected_cap: &str) -> Vec<String> {
    let pull = bound_pull(row, m, Some(H1));
    let labels = canonical_labels(&pull.labels);
    assert_ne!(decide_pr(&pull, &labels).1, Verdict::Step(Step::Doctor), "{slug}");
    let spans = exported(|| {
        note_refusal(slug, &pull, m);
        note_refusal(slug, &pull, m);
    });
    spans
        .iter()
        .map(|span| {
            assert_grant(span, slug, 3, "refused", expected_cap);
            assert_eq!(span.get("loom.doctor_grant.expiry"), None);
            let reason = span.get("loom.doctor_grant.refusal").unwrap().to_string();
            assert_eq!(pull.grant_refusal(&labels), Some(reason.as_str()), "the draw's");
            reason
        })
        .collect()
}

#[test]
fn a_refused_span_exports_the_draw_s_reason() {
    use crate::champion_hold::ratification::HOLD_REASON;
    let held = || FakeForge::capped(H1).thread;
    // Capped, with no Champion hold on the thread.
    let unheld = || {
        vec![
            bot(2, "<!-- loom:doctor-cycle-cap -->\nparked"),
            grant_record(3, H1),
        ]
    };
    let leftover = crate::park_record::render_park(
        &[],
        Some(crate::champion_hold::HOLD_BY),
        Some("2026-12-22T15:11:22Z"),
        Some(HOLD_REASON),
    );
    let blocked: &[&str] = &[CHANGES, "loom:blocked"];
    let routed: &[&str] = &[CHANGES, "loom:blocked", OPERATOR];
    let cases = [
        ("operator_hold", held(), routed, Some(DECISION.into())),
        ("no_sweep_park", unheld(), blocked, None),
        ("independent_park", held(), blocked, Some(PARK.into())),
        ("unreleased_hold_record", unheld(), blocked, Some(leftover)),
        ("frozen_label", held(), &[CHANGES, "loom:blocked", "loom:frozen"], None),
        ("labels_not_grantable", held(), &["loom:review-requested", "loom:blocked"], None),
    ];
    for (expected, thread, labels, body) in cases {
        let slug = format!("grant-export/{expected}");
        let m = markers_of(&slug, thread);
        let mut row = row(21, labels);
        row.body = body;
        assert_eq!(refusals(&slug, &m, &row, "doctor_cycle_cap"), [expected]);
    }
}

#[test]
fn a_refusal_is_one_span_per_grant_and_reason() {
    let slug = "grant-export/repeats";
    let m = markers_of(slug, FakeForge::capped(H1).thread);
    let mut parked = row(21, &[CHANGES, "loom:blocked"]);
    parked.body = Some(PARK.into());
    let frozen = row(21, &[CHANGES, "loom:blocked", "loom:frozen"]);
    assert_eq!(refusals(slug, &m, &parked, "doctor_cycle_cap"), ["independent_park"]);
    assert_eq!(refusals(slug, &m, &frozen, "doctor_cycle_cap"), ["frozen_label"]);
    assert!(
        refusals(slug, &m, &parked, "doctor_cycle_cap").is_empty(),
        "A, B, A reports A once"
    );
    let mut thread = FakeForge::capped(H1).thread;
    thread.retain(|r| r["id"] != 3);
    thread.push(grant_record(100, H1));
    let next = markers_of(slug, thread);
    let pull = bound_pull(&frozen, &next, Some(H1));
    let spans = exported(|| note_refusal(slug, &pull, &next));
    assert_eq!(spans.len(), 1, "another grant reports for itself");
    assert_grant(&spans[0], slug, 100, "refused", "doctor_cycle_cap");
}

/// A consumed cycle keeps the PR capped at its head for the draw even with no
/// cap marker read, so a grant refused there is still reported.
#[test]
fn a_cap_held_by_a_consumed_cycle_still_reports_the_refusal() {
    let slug = "grant-export/consumed-cycle";
    let p = policy();
    let mut forge = FakeForge::capped(H1);
    consume_with(&mut forge, 21, &grant(3, H1), &p, "step-doctor-21-1").unwrap();
    let mut m = markers_of(slug, FakeForge::capped(H1).thread);
    m.grant_cycle = doctor_grant::read(&forge.thread, &p, "o/r#21").consumed;
    assert!(m.grant_cycle.is_some());
    m.doctor_cycle_capped = false;
    m.explicit_cycle_cap = false;
    let frozen = row(21, &[CHANGES, "loom:blocked", "loom:frozen"]);
    assert_eq!(refusals(slug, &m, &frozen, "consumed_cycle"), ["frozen_label"]);
}

#[test]
#[serial_test::serial(loom_config_env)]
fn refused_spans_follow_the_pull_listing_when_issue_rows_disagree() {
    use crate::forge_pull_listing::RestPull;
    use crate::step_dispatch::gather::{build_inputs, pulls_for_draw, IssueFacts};
    use crate::work_finder::step_item::{classify, HostInput, RepoInput};

    let slug = "grant-export/listings-disagree";
    let p = policy();
    let root = tempfile::tempdir().unwrap();
    let heads = HashMap::from([(21, H1.to_string())]);
    let markers = HashMap::from([(21, markers_of(slug, FakeForge::capped(H1).thread))]);
    let mut issue_row = row(21, &[CHANGES, "loom:blocked", "loom:frozen"]);
    issue_row.body = Some(PARK.into());
    let rows = [issue_row];
    let mut live = RestPull {
        number: 21,
        labels: row(21, &[CHANGES, "loom:blocked"]).labels,
        head_sha: Some(H1.into()),
        ..RestPull::default()
    };
    let gather = |live: &RestPull| {
        let full = HashMap::from([(live.number, live.clone())]);
        let pulls = pulls_for_draw(&rows, &full, &markers, &heads, slug, &p, false);
        let inputs = build_inputs(
            &rows,
            pulls,
            &IssueFacts::default(),
            RepoInput {
                slug: slug.into(),
                ..RepoInput::default()
            },
            HostInput::default(),
        );
        let items = classify(&inputs);
        let spans = exported(|| {
            assert_eq!(
                tick(&inputs, root.path(), Path::new("unused"), &rows, &markers, &heads, false),
                0
            );
        });
        (items[0].step(), spans)
    };

    let (step, spans) = gather(&live);
    assert_eq!(step, Some(Step::Doctor));
    assert_eq!(spans.len(), 1, "stale issue labels and body must not report a refusal");
    assert_grant(&spans[0], slug, 3, "issued", "doctor_cycle_cap");

    live.body = Some(PARK.into());
    let (step, spans) = gather(&live);
    assert_ne!(step, Some(Step::Doctor));
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].get(REFUSAL_KEY), Some("independent_park"));

    live.labels.push("loom:frozen".into());
    let (step, spans) = gather(&live);
    assert_ne!(step, Some(Step::Doctor));
    assert_eq!(spans.len(), 1, "the first frozen draw still reports its refusal");
    assert_grant(&spans[0], slug, 3, "refused", "doctor_cycle_cap");
    assert_eq!(spans[0].get(REFUSAL_KEY), Some("frozen_label"));
}
