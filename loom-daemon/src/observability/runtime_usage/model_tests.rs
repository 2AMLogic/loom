//! Per-model usage spans, scope, deterministic ids and USD estimates
//! (Issues #9204, #9303).

use chrono::{Duration, Utc};

use super::cost::{Pricing, COMPILED_VERIFIED_ON};
use super::spans::{model_usage_spans, per_model, UsageScope};
use super::*;
use crate::activity::pricing_card::{shipped_asset_path, PricingCard};
use crate::telemetry::trace::{SpanStatus, TraceContext};

fn model(name: &str, input: i64, output: i64, read: i64, w5: i64, w1: i64) -> ModelUsageTotals {
    ModelUsageTotals {
        model: name.into(),
        speed: "standard".into(),
        service_tier: "standard".into(),
        input,
        cache_read: read,
        cache_write_5m: w5,
        cache_write_1h: w1,
        output,
        ..ModelUsageTotals::default()
    }
}

/// An Opus 5 parent with a Haiku 4.5 subagent — the mixed-price run #9204
/// is about.
fn two_models() -> Vec<ModelUsageTotals> {
    vec![
        model("claude-opus-5", 1000, 2000, 10_000, 4000, 3000),
        model("claude-haiku-4-5", 2000, 1000, 20_000, 1000, 5000),
    ]
}

fn spans_for(rows: &[ModelUsageTotals], pricing: &Pricing<'_>) -> Vec<SpanRecord> {
    let at = Utc::now();
    model_usage_spans(
        &TraceContext::root(true),
        (at, at),
        rows,
        UsageScope::Attempt,
        &TraceAttributes::new(),
        pricing,
    )
}

fn usd(span: &SpanRecord) -> f64 {
    span.attributes["loom.cost.usd_estimate"].parse().unwrap()
}

#[test]
fn each_model_is_priced_at_its_own_rates_with_both_cache_write_tiers() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
        let spans = spans_for(&two_models(), &pricing);
        assert_eq!(spans.len(), 2, "one span per model");
        let by_model = |m: &str| {
            spans
                .iter()
                .find(|s| s.attributes["loom.model"] == m)
                .unwrap()
        };
        // Opus 5: $5/$25 per MTok; read 0.1x, 5m write 1.25x, 1h write 2x.
        // 1000*.005 + 2000*.025 + 10000*.0005 + 4000*.00625 + 3000*.01 (per 1k)
        let opus = by_model("claude-opus-5");
        assert!((usd(opus) - 0.115).abs() < 1e-9, "{}", usd(opus));
        // Haiku 4.5: $1/$5 per MTok.
        // 2000*.001 + 1000*.005 + 20000*.0001 + 1000*.00125 + 5000*.002
        let haiku = by_model("claude-haiku-4-5");
        assert!((usd(haiku) - 0.02025).abs() < 1e-9, "{}", usd(haiku));
        assert_eq!(opus.attributes["gen_ai.cost.usd_estimate"], "0.115000");
        assert_eq!(opus.attributes["loom.tokens.cache_write_5m"], "4000");
        assert_eq!(opus.attributes["loom.tokens.cache_write_1h"], "3000");
        assert_eq!(opus.attributes["loom.tokens.cache_write"], "7000");
        assert_eq!(opus.attributes["loom.pricing.source"], pricing.source());
        assert_eq!(opus.attributes["loom.pricing.verified_on"], "2026-09-18");
        assert_eq!(opus.attributes["loom.usage.scope"], "attempt");
    }
}

#[test]
fn the_compiled_cards_verified_on_matches_the_shipped_asset() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    assert_eq!(
        shipped.verified_on().format("%Y-%m-%d").to_string(),
        COMPILED_VERIFIED_ON,
        "bump COMPILED_VERIFIED_ON with the compiled card"
    );
}

#[test]
fn an_unknown_model_gets_its_tokens_but_no_fabricated_cost() {
    let spans = spans_for(
        &[
            model("mystery-model-9", 5, 6, 7, 8, 9),
            model(UNATTRIBUTED, 1, 1, 0, 0, 0),
        ],
        &Pricing::with(None),
    );
    assert_eq!(spans.len(), 2);
    for span in &spans {
        assert!(span.attributes.contains_key("loom.tokens.total"));
        // #16149: the gap is on the span, not only in the log.
        assert_eq!(span.attributes["loom.pricing.source"], "unpriced");
        for key in [
            "loom.cost.usd_estimate",
            "gen_ai.cost.usd_estimate",
            "loom.pricing.verified_on",
        ] {
            assert!(!span.attributes.contains_key(key), "{key} on {:?}", span.attributes);
        }
    }
}

/// #16149 gave the fleet's glm-5.4 rows — the 646-span "(empty)" column in
/// the issue — a plan-credit estimate and the `unpriced` marker; #16193
/// (vendor list price read 2026-12-21) filled in the dollars. So the spans
/// now carry BOTH figures on both cards, no marker, and every key they carry
/// survives the export allowlists whole. 1,000 uncached input + 1,000 output
/// of glm-5.4: USD 0.0014 + 0.0044 = 0.0058 and, at 4.6 / 16,
/// (4,600 + 16,000) / 10,000 = 2.06 credits.
#[test]
fn glm_5_4_usage_spans_carry_their_dollars_and_plan_credits_on_both_cards() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
        let spans = spans_for(
            &[
                model("glm-5.4", 1000, 1000, 0, 0, 0),
                model("zai-coding-plan/glm-5.4", 1000, 1000, 0, 0, 0),
            ],
            &pricing,
        );
        assert_eq!(spans.len(), 2, "one span per model spelling");
        for span in &spans {
            assert_eq!(
                span.attributes["loom.cost.usd_estimate"], "0.005800",
                "{:?}",
                span.attributes["loom.model"]
            );
            assert_eq!(span.attributes["gen_ai.cost.usd_estimate"], "0.005800");
            assert_eq!(span.attributes["loom.pricing.source"], pricing.source());
            assert_eq!(
                span.attributes["loom.cost.plan_credits_estimate"], "2.0600",
                "{:?}",
                span.attributes["loom.model"]
            );
            assert_eq!(
                span.attributes["loom.pricing.plan_credits_verified_on"],
                crate::activity::resource_usage::PLAN_CREDITS_VERIFIED_ON
            );
            assert_eq!(span.clone().bounded(), *span, "every key survives the span allowlist");
        }
    }
}

/// The near-misses keep the #16149 marker: `glm-5.4-flash` is not the
/// flagship and `openai/glm-5.4` is not a spelling the Z.ai rows list, so
/// their tokens go out with no dollars, no credits and `unpriced` said aloud.
#[test]
fn glm_5_4_near_miss_usage_spans_stay_unpriced_on_both_cards() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
        for id in ["glm-5.4-flash", "openai/glm-5.4"] {
            let spans = spans_for(&[model(id, 1000, 1000, 0, 0, 0)], &pricing);
            assert_eq!(spans.len(), 1, "{id}");
            let span = &spans[0];
            assert!(span.attributes.contains_key("loom.tokens.total"), "{id}");
            assert_eq!(span.attributes["loom.pricing.source"], "unpriced", "{id}");
            for key in [
                "loom.cost.usd_estimate",
                "gen_ai.cost.usd_estimate",
                "loom.pricing.verified_on",
                "loom.cost.plan_credits_estimate",
                "loom.pricing.plan_credits_verified_on",
            ] {
                assert!(!span.attributes.contains_key(key), "{key} on {id}: {:?}", span.attributes);
            }
        }
    }
}
#[test]
fn codex_models_are_priced_on_both_cards() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
        let spans = spans_for(
            &[
                model("gpt-6.1-sol", 1_000_000, 100_000, 500_000, 0, 0),
                model("gpt-6-astra", 1000, 1000, 0, 0, 0),
            ],
            &pricing,
        );
        assert_eq!(spans.len(), 2);
        for span in &spans {
            for key in [
                "gen_ai.cost.usd_estimate",
                "loom.pricing.verified_on",
                "loom.pricing.source",
            ] {
                assert!(span.attributes.contains_key(key), "{key} missing");
            }
        }
        let sol = spans
            .iter()
            .find(|s| s.attributes["loom.model"] == "gpt-6.1-sol")
            .unwrap();
        // 1M in @ $2 + 0.1M out @ $10 + 0.5M cached @ $0.10 = 2 + 1 + 0.05
        assert!((usd(sol) - 3.05).abs() < 1e-6, "{}", usd(sol));
    }
}

/// #14842: a GLM usage span — the 2,009-row gap the issue was filed over —
/// carries the estimate and pricing provenance on BOTH cards, bare and
/// provider-qualified. 1,000 uncached input + 1,000 output tokens of
/// `glm-5.3-flash` at the 2026-11-21 list prices ($0.15/$0.50 per MTok):
/// 0.00015 + 0.0005 = USD 0.000650.
#[test]
fn glm_flash_usage_spans_carry_a_usd_estimate_on_both_cards() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
        let spans = spans_for(
            &[
                model("glm-5.3-flash", 1000, 1000, 0, 0, 0),
                model("zai-coding-plan/glm-5.3-flash", 1000, 1000, 0, 0, 0),
            ],
            &pricing,
        );
        assert_eq!(spans.len(), 2, "one span per model spelling");
        for span in &spans {
            assert_eq!(
                span.attributes["loom.cost.usd_estimate"], "0.000650",
                "{:?}",
                span.attributes["loom.model"]
            );
            assert_eq!(span.attributes["gen_ai.cost.usd_estimate"], "0.000650");
            assert_eq!(
                span.attributes["loom.pricing.verified_on"], "2026-09-18",
                "the card-wide date stays at the OLDEST vendor check"
            );
            assert_eq!(span.attributes["loom.pricing.source"], pricing.source());
        }
    }
}

/// #14842: disjoint cached-input and cache-write buckets. Neither vendor
/// publishes a write price, so a write bills at the uncached INPUT rate while
/// a read bills at the much cheaper cached rate — equal 1k buckets must not
/// fold into one rate. glm-5.3: 0.00026 + 0.0014 + 0.0014 = 0.00306;
/// gemini-4-carbon: 0.0002 + 0.004 + 0.004 = 0.0082.
#[test]
fn glm_and_gemini_cache_reads_and_writes_bill_at_disjoint_rates() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
        let spans = spans_for(&[model("glm-5.3", 0, 0, 1000, 1000, 1000)], &pricing);
        assert_eq!(spans.len(), 1);
        assert!((usd(&spans[0]) - 0.00306).abs() < 1e-9, "{}", usd(&spans[0]));

        let spans = spans_for(&[model("google/gemini-4-carbon", 0, 0, 1000, 1000, 1000)], &pricing);
        assert_eq!(spans.len(), 1);
        assert!((usd(&spans[0]) - 0.0082).abs() < 1e-9, "{}", usd(&spans[0]));
    }
}

/// #16165: an `agy` usage row carries the model id the CLI resolved — on
/// build 1.5.18 a bare `gemini-4-neon` resolves to `gemini-4-neon-medium`
/// (#15474). Google lists low/medium/high/xhigh as the thinking LEVELS of the
/// one `gemini-4-neon` SKU and publishes a single Standard price for it, so
/// every spelling carries that row's estimate on BOTH cards: 1,000 uncached
/// input + 1,000 output tokens at $3/$15 per MTok = USD 0.018000, with the
/// variant intact in `loom.model`. A near-miss keeps its tokens and gets no
/// estimate.
#[test]
fn gemini_4_neon_thinking_level_variants_carry_a_usd_estimate_on_both_cards() {
    let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
    for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
        for id in [
            "gemini-4-neon-low",
            "google/gemini-4-neon-low",
            "gemini-4-neon-medium",
            "google/gemini-4-neon-medium",
            "gemini-4-neon-high",
            "google/gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "google/gemini-4-neon-xhigh",
        ] {
            assert!(pricing.rates(id).is_some(), "{id} on the {} card", pricing.source());
            let spans = spans_for(&[model(id, 1000, 1000, 0, 0, 0)], &pricing);
            assert_eq!(spans.len(), 1, "{id}");
            assert_eq!(spans[0].attributes["loom.model"], id, "the variant is never stripped");
            assert_eq!(
                spans[0].attributes["loom.cost.usd_estimate"],
                "0.018000",
                "{id} on the {} card",
                pricing.source()
            );
            assert_eq!(spans[0].attributes["gen_ai.cost.usd_estimate"], "0.018000", "{id}");
            assert_eq!(spans[0].attributes["loom.pricing.source"], pricing.source());
        }
        for id in ["gemini-4-neon-medium-lite", "google/gemini-4-neon-foo"] {
            assert!(pricing.rates(id).is_none(), "{id} must stay unpriced");
            let spans = spans_for(&[model(id, 1000, 1000, 0, 0, 0)], &pricing);
            assert_eq!(spans.len(), 1, "{id}");
            assert!(spans[0].attributes.contains_key("loom.tokens.total"), "{id}");
            assert!(
                !spans[0].attributes.contains_key("loom.cost.usd_estimate"),
                "{id} must get no fabricated estimate"
            );
        }
    }
}

const UNATTRIBUTED: &str = crate::script_helpers::sweep_experiment::UNATTRIBUTED_MODEL;

#[test]
fn per_model_spans_sum_to_the_execution_total_and_fold_speed_tiers() {
    let mut rows = two_models();
    let mut fast = model("claude-opus-5", 1, 1, 1, 1, 1);
    fast.speed = "fast".into();
    rows.push(fast);
    assert_eq!(per_model(&rows).len(), 2, "speed/tier rows fold per model");
    let spans = spans_for(&rows, &Pricing::with(None));
    let total: i64 = spans
        .iter()
        .map(|s| s.attributes["loom.tokens.total"].parse::<i64>().unwrap())
        .sum();
    assert_eq!(total, TokenUsage::from_models(&rows).total());
}

#[test]
fn per_model_ids_are_distinct_and_stable_across_re_emits() {
    let parent = TraceContext::root(true);
    let at = Utc::now();
    let emit = |scope| {
        model_usage_spans(
            &parent,
            (at, at + Duration::seconds(1)),
            &two_models(),
            scope,
            &TraceAttributes::new(),
            &Pricing::with(None),
        )
    };
    let first = emit(UsageScope::Execution);
    let again = emit(UsageScope::Execution);
    let attempt = emit(UsageScope::Attempt);
    assert_ne!(first[0].context.span_id, first[1].context.span_id);
    assert_eq!(first[0].context, again[0].context);
    assert_eq!(first[1].context, again[1].context);
    assert_ne!(first[0].context.span_id, attempt[0].context.span_id, "scope is in the key");
}

#[test]
fn a_re_emitted_execution_usage_is_not_journalled_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = TraceStore::new(root);
    let saved = store.load_or_create(root, "sweep-9").unwrap();
    let journal = Journal::for_context(&store.path(root, "sweep-9"));
    let t0 = Utc::now() - Duration::minutes(5);
    let run = journal
        .start(
            saved.context.child(),
            Some(&saved.context),
            SpanName::RuntimeRun,
            t0,
            TraceAttributes::new(),
        )
        .unwrap();
    journal
        .finish(&run, t0 + Duration::minutes(1), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();
    let window = (t0, Utc::now());
    let rows = two_models();
    let first = journal_usage(root, "sweep-9", window, Some(&rows), Some("claude")).unwrap();
    assert_eq!(first.len(), 2);
    assert!(first
        .iter()
        .all(|s| s.attributes["loom.usage.scope"] == "execution"
            && s.attributes["loom.sweep_id"] == "sweep-9"
            && s.attributes["loom.runtime"] == "claude"));
    let second = journal_usage(root, "sweep-9", window, Some(&rows), Some("claude")).unwrap();
    assert!(second.is_empty(), "same deterministic ids: {second:?}");
}

#[test]
fn every_new_usage_key_survives_both_allowlists() {
    let spans = spans_for(&two_models(), &Pricing::with(None));
    for span in &spans {
        assert_eq!(span.clone().bounded(), *span, "every key survives the span allowlist");
    }
    let collector = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../defaults/observability/collector/config.yaml"),
    )
    .unwrap();
    for key in crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS {
        assert!(collector.contains(&format!("\"{key}\"")), "{key} missing from keep_keys");
    }
}

/// The usage span for `rows` stamped with `runtime`.
fn spans_for_runtime(runtime: &str, rows: &[ModelUsageTotals]) -> Vec<SpanRecord> {
    let at = Utc::now();
    let mut common = TraceAttributes::new();
    common.insert("loom.runtime".into(), runtime.into());
    model_usage_spans(
        &TraceContext::root(true),
        (at, at),
        rows,
        UsageScope::Execution,
        &common,
        &Pricing::with(None),
    )
}

const CACHE_WRITE_ATTRIBUTES: [&str; 4] = [
    "loom.tokens.cache_write",
    "loom.tokens.cache_write_5m",
    "loom.tokens.cache_write_1h",
    "gen_ai.usage.cache_creation_input_tokens",
];

#[test]
fn a_codex_row_with_no_cache_write_leaves_the_cache_write_counters_absent() {
    // Issue #14166: Codex reports no cache-write counter on most versions and
    // its reader maps that to 0, so the span must not claim a measured zero.
    let spans = spans_for_runtime("codex", &[model("gpt-fixture", 600, 100, 400, 0, 0)]);
    let [span] = spans.as_slice() else {
        panic!("one span: {spans:?}")
    };
    for key in CACHE_WRITE_ATTRIBUTES {
        assert!(
            !span.attributes.contains_key(key),
            "{key} must be absent: {:?}",
            span.attributes
        );
    }
    // The counters the CLI does report are still there.
    assert_eq!(span.attributes["loom.tokens.input"], "600");
    assert_eq!(span.attributes["loom.tokens.cache_read"], "400");
    assert_eq!(span.attributes["loom.tokens.output"], "100");
}

#[test]
fn a_codex_row_that_did_report_cache_writes_keeps_them() {
    let spans = spans_for_runtime("codex", &[model("gpt-fixture", 600, 100, 400, 50, 0)]);
    let [span] = spans.as_slice() else {
        panic!("one span: {spans:?}")
    };
    assert_eq!(span.attributes["loom.tokens.cache_write"], "50");
    assert_eq!(span.attributes["loom.tokens.cache_write_5m"], "50");
    assert_eq!(span.attributes["gen_ai.usage.cache_creation_input_tokens"], "50");
    assert!(
        !span.attributes.contains_key("loom.usage.prompt_cache_ttl"),
        "codex flat cache writes must not fabricate a prompt_cache_ttl"
    );
}

#[test]
fn a_runtime_that_reports_cache_writes_keeps_a_measured_zero() {
    for runtime in ["claude", "opencode"] {
        let spans = spans_for_runtime(runtime, &[model("m", 1, 1, 1, 0, 0)]);
        let [span] = spans.as_slice() else {
            panic!("one span: {spans:?}")
        };
        for key in CACHE_WRITE_ATTRIBUTES {
            assert_eq!(span.attributes[key], "0", "{runtime}: a measured zero is exported: {key}");
        }
    }
}

#[test]
fn prompt_cache_ttl_emits_only_for_measured_claude_rows() {
    // Non-Claude runtimes map TTL-less flat writes into 5m or 1h for pricing;
    // they must never fabricate loom.usage.prompt_cache_ttl.
    for (runtime, w5, w1) in [("codex", 50, 0), ("opencode", 0, 50), ("kimi", 50, 0)] {
        let spans = spans_for_runtime(runtime, &[model("m", 10, 5, 20, w5, w1)]);
        assert!(
            !spans[0]
                .attributes
                .contains_key("loom.usage.prompt_cache_ttl"),
            "{runtime} must not fabricate prompt_cache_ttl: {:?}",
            spans[0].attributes
        );
    }

    // Legacy flat-only Claude fallback (cache_write_ttl_measured == false) also omits TTL.
    let legacy_claude = model("claude-opus-5", 10, 5, 20, 0, 500);
    let legacy_spans = spans_for_runtime("claude", &[legacy_claude]);
    assert!(
        !legacy_spans[0]
            .attributes
            .contains_key("loom.usage.prompt_cache_ttl"),
        "flat-only Claude fallback must not fabricate prompt_cache_ttl"
    );

    // Measured Claude splits emit 5m / 1h / mixed, and omit when both writes are 0.
    for (w5, w1, expected) in [
        (500, 0, Some("5m")),
        (0, 500, Some("1h")),
        (200, 300, Some("mixed")),
        (0, 0, None),
    ] {
        let mut row = model("claude-opus-5", 10, 5, 20, w5, w1);
        row.cache_write_ttl_measured = true;
        let spans = spans_for_runtime("claude", &[row]);
        assert_eq!(
            spans[0]
                .attributes
                .get("loom.usage.prompt_cache_ttl")
                .map(String::as_str),
            expected,
            "w5={w5} w1={w1}"
        );
    }
}

#[test]
fn zero_turn_row_omits_turn_and_first_turn_attributes() {
    let spans = spans_for_runtime("claude", &[model("claude-opus-5", 10, 5, 20, 0, 0)]);
    let attrs = &spans[0].attributes;
    for key in [
        "loom.usage.turn_count",
        "loom.tokens.first_turn_cache_read",
        "loom.tokens.first_turn_cache_write",
    ] {
        assert!(!attrs.contains_key(key), "0-turn row must omit {key}: {attrs:?}");
    }
}

#[test]
fn per_model_keeps_chronologically_earliest_first_turn_across_tiers() {
    use chrono::TimeZone;

    let t1 = Utc.with_ymd_and_hms(2026, 12, 7, 1, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 12, 7, 1, 5, 0).unwrap();
    // "fast" sorts before "standard" in BTreeMap order, even though "standard" ran first.
    let fast_later = ModelUsageTotals {
        model: "claude-opus-5".into(),
        speed: "fast".into(),
        service_tier: "standard".into(),
        turn_count: 2,
        first_turn_cache_read: Some(90_000),
        first_turn_cache_write: Some(1_000),
        first_turn_at: Some(t2),
        cache_write_5m: 1_000,
        cache_write_ttl_measured: true,
        ..ModelUsageTotals::default()
    };
    let standard_earlier = ModelUsageTotals {
        model: "claude-opus-5".into(),
        speed: "standard".into(),
        service_tier: "standard".into(),
        turn_count: 1,
        first_turn_cache_read: Some(10_000),
        first_turn_cache_write: Some(45_000),
        first_turn_at: Some(t1),
        cache_write_5m: 45_000,
        cache_write_ttl_measured: true,
        ..ModelUsageTotals::default()
    };

    let folded = per_model(&[fast_later, standard_earlier]);
    assert_eq!(folded.len(), 1);
    assert_eq!(folded[0].turn_count, 3);
    assert_eq!(folded[0].first_turn_at, Some(t1));
    assert_eq!(folded[0].first_turn_cache_read, Some(10_000));
    assert_eq!(folded[0].first_turn_cache_write, Some(45_000));
    assert!(folded[0].cache_write_ttl_measured);
}
