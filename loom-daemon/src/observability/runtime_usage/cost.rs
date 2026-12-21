//! USD estimates for `loom.runtime.usage` spans, from the daemon's own rate
//! card (Issue #9204, folded into #9303), plus the Z.ai plan-credit estimate
//! (#16149).
//!
//! One pricing table: the resync-delivered `.loom/pricing.json` asset when it
//! loaded cleanly, else the card compiled into this build
//! ([`crate::activity::pricing_card`], [`ModelPricing`]). Each model row is
//! priced with its 5-minute and 1-hour cache writes at their own rates.
//!
//! **A model the card does not know gets no estimate.** `ModelPricing::for_model`
//! prices an unknown id as Sonnet; that fallback is a fabricated number, and
//! "unknown is never exported as a number" is the rule these spans follow, so
//! this module uses the `Option`-returning lookup and omits the USD attributes
//! instead — and, since #16149, says so on the span: a row with tokens and no
//! USD rate carries `loom.pricing.source=unpriced`, because a silent absence
//! read as a silent 0 across the fleet. The estimate also ignores
//! `speed`/`service_tier` (the card has no per-tier rows), which the schema
//! docs say.
//!
//! **Plan credits are a separate figure.** A model on the Z.ai Coding Plan
//! burns plan credits by a per-model, per-token-class weight
//! ([`plan_credits`]). A GLM-5.4 launch had published credit weights but no
//! published USD list price until #16193 (read 2026-12-21); since then it
//! carries both figures. Either way a span carries
//! `loom.cost.plan_credits_estimate` beside — never inside — the USD figure,
//! and a credit count is never presented as dollars.

use crate::activity::pricing_card::{self, PricingCard};
use crate::activity::resource_usage::{self, ModelPricing};
use crate::script_helpers::sweep_experiment::ModelUsageTotals;
use crate::telemetry::trace::TraceAttributes;

/// The date the **compiled** rate card was last verified. Held equal to the
/// shipped `defaults/pricing.json`'s `verified_on` by a test, since the two
/// cards are themselves held in agreement.
pub const COMPILED_VERIFIED_ON: &str = "2026-09-18";

/// `loom.pricing.source` on a span whose tokens no USD rate row covers
/// (#16149): the price is unknown, not zero.
pub const UNPRICED: &str = "unpriced";

/// `loom.cost.plan_credits_estimate`: the Z.ai Coding Plan credits a span's
/// tokens burn at the published (peak-hour) weights (#16149).
pub const PLAN_CREDITS_ESTIMATE_KEY: &str = "loom.cost.plan_credits_estimate";

/// `loom.pricing.plan_credits_verified_on`: the date those weights were last
/// read off the vendor page.
pub const PLAN_CREDITS_VERIFIED_ON_KEY: &str = "loom.pricing.plan_credits_verified_on";

/// `true` the first time this process sees `model` unpriced, so the WARN fires
/// once per model rather than once per usage span (#10750).
fn first_unpriced_sighting(model: &str) -> bool {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
        std::sync::Mutex::new(None);
    let mut guard = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .get_or_insert_with(std::collections::HashSet::new)
        .insert(model.to_string())
}

/// Whether `row` spent anything there is to price.
fn has_tokens(row: &ModelUsageTotals) -> bool {
    row.input != 0
        || row.output != 0
        || row.cache_read != 0
        || row.cache_write_5m != 0
        || row.cache_write_1h != 0
}

/// The rate card an estimate is computed from, and its reproducible identity.
#[derive(Debug, Clone, Copy)]
pub struct Pricing<'a> {
    /// `None` = the compiled card.
    card: Option<&'a PricingCard>,
}

impl Pricing<'static> {
    /// The card in effect for this process.
    #[must_use]
    pub fn active() -> Self {
        Self {
            card: pricing_card::active(),
        }
    }
}

impl<'a> Pricing<'a> {
    /// An explicit card (`None` = compiled), for tests.
    #[must_use]
    pub fn with(card: Option<&'a PricingCard>) -> Self {
        Self { card }
    }

    /// `asset` or `compiled` (`loom.pricing.source`).
    #[must_use]
    pub fn source(&self) -> &'static str {
        if self.card.is_some() {
            "asset"
        } else {
            "compiled"
        }
    }

    /// The card's `verified_on` date (`loom.pricing.verified_on`).
    #[must_use]
    pub fn verified_on(&self) -> String {
        self.card.map_or_else(
            || COMPILED_VERIFIED_ON.to_string(),
            |c| c.verified_on().format("%Y-%m-%d").to_string(),
        )
    }

    /// `model`'s rates, or `None` when no row matches.
    #[must_use]
    pub fn rates(&self, model: &str) -> Option<ModelPricing> {
        ModelPricing::resolve_with(self.card, model)
    }

    /// The USD estimate for one model's totals, or `None` for an unknown model.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn usd(&self, row: &ModelUsageTotals) -> Option<f64> {
        let p = self.rates(&row.model)?;
        let per_1k = |tokens: i64, rate: f64| tokens as f64 / 1000.0 * rate;
        Some(
            per_1k(row.input, p.input_cost_per_1k)
                + per_1k(row.output, p.output_cost_per_1k)
                + per_1k(row.cache_read, p.cache_read_cost_per_1k)
                + per_1k(row.cache_write_5m, p.cache_write_cost_per_1k)
                + per_1k(row.cache_write_1h, p.cache_write_1h_cost_per_1k),
        )
    }

    /// The Z.ai Coding Plan credits `row`'s tokens burn (#16149), or `None`
    /// for a model the vendor publishes no credit weights for.
    ///
    /// The vendor's formula has three token classes and no cache-write term;
    /// a cache-write token bills here as **uncached input**, the same reading
    /// of a write-as-miss table the USD card takes for this vendor
    /// (`ModelPricing::glm_gemini`), so the two figures on one span agree
    /// about what a write is. At the published peak-hour rate, which the
    /// vendor halves off-peak: the upper bound.
    #[must_use]
    pub fn plan_credits(&self, row: &ModelUsageTotals) -> Option<f64> {
        let weights = resource_usage::plan_credits(&row.model)?;
        let uncached_input = row
            .input
            .saturating_add(row.cache_write_5m)
            .saturating_add(row.cache_write_1h);
        Some(weights.estimate(uncached_input, row.cache_read, row.output))
    }

    /// The cost attributes for `row`.
    ///
    /// - a priced model: `loom.cost.usd_estimate`, `gen_ai.cost.usd_estimate`,
    ///   `loom.pricing.{verified_on,source}`;
    /// - a model with tokens and no USD rate: `loom.pricing.source=unpriced`
    ///   and no USD figure (never a fabricated one);
    /// - a model with published credit weights: `loom.cost.plan_credits_estimate`
    ///   and `loom.pricing.plan_credits_verified_on`, beside either of the
    ///   above.
    #[must_use]
    pub fn attributes(&self, row: &ModelUsageTotals) -> TraceAttributes {
        let mut attributes = TraceAttributes::new();
        match self.usd(row) {
            Some(usd) => {
                let usd = format!("{usd:.6}");
                for (key, value) in [
                    ("loom.cost.usd_estimate", usd.clone()),
                    ("gen_ai.cost.usd_estimate", usd),
                    ("loom.pricing.verified_on", self.verified_on()),
                    ("loom.pricing.source", self.source().to_string()),
                ] {
                    attributes.insert(key.to_string(), value);
                }
            }
            None if has_tokens(row) => {
                if first_unpriced_sighting(&row.model) {
                    log::warn!(
                        "loom.runtime.usage exported without a USD estimate: model '{}' is not on \
                         the pricing card (add a row to defaults/pricing.json and the compiled card)",
                        row.model
                    );
                }
                attributes.insert("loom.pricing.source".to_string(), UNPRICED.to_string());
            }
            None => {}
        }
        if let Some(credits) = self.plan_credits(row) {
            attributes.insert(PLAN_CREDITS_ESTIMATE_KEY.to_string(), format!("{credits:.4}"));
            attributes.insert(
                PLAN_CREDITS_VERIFIED_ON_KEY.to_string(),
                resource_usage::PLAN_CREDITS_VERIFIED_ON.to_string(),
            );
        }
        attributes
    }
}

#[cfg(test)]
mod unpriced_tests {
    use super::*;
    use crate::activity::pricing_card::shipped_asset_path;

    fn row(model: &str, input: i64, output: i64, read: i64, w5: i64, w1: i64) -> ModelUsageTotals {
        ModelUsageTotals {
            model: model.into(),
            input,
            cache_read: read,
            cache_write_5m: w5,
            cache_write_1h: w1,
            output,
            ..ModelUsageTotals::default()
        }
    }

    #[test]
    fn unpriced_warning_is_deduplicated_per_model() {
        assert!(first_unpriced_sighting("unit-test-unpriced-a"));
        assert!(!first_unpriced_sighting("unit-test-unpriced-a"));
        assert!(first_unpriced_sighting("unit-test-unpriced-b"));
    }

    /// #16149: a model with tokens and no USD rate says so on the span, on
    /// both cards — the absence that read as a silent 0 across the fleet.
    #[test]
    fn a_model_with_tokens_and_no_rate_is_marked_unpriced_on_both_cards() {
        let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
        for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
            for model in ["mystery-model-9", "glm-5.4-flash", "zai/glm-5.4-flash"] {
                let attributes = pricing.attributes(&row(model, 5, 6, 7, 8, 9));
                assert_eq!(attributes["loom.pricing.source"], UNPRICED, "{model}");
                for key in [
                    "loom.cost.usd_estimate",
                    "gen_ai.cost.usd_estimate",
                    "loom.pricing.verified_on",
                    PLAN_CREDITS_ESTIMATE_KEY,
                    PLAN_CREDITS_VERIFIED_ON_KEY,
                ] {
                    assert!(!attributes.contains_key(key), "{key} on {model}: {attributes:?}");
                }
            }
        }
    }

    /// Nothing spent, nothing to flag: an unknown model with no tokens carries
    /// no marker, so the marker keeps meaning "tokens went unpriced".
    #[test]
    fn an_unknown_model_with_no_tokens_carries_no_marker() {
        let attributes = Pricing::with(None).attributes(&row("mystery-model-9", 0, 0, 0, 0, 0));
        assert!(attributes.is_empty(), "{attributes:?}");
    }

    const GLM_5_4_IDS: &[&str] = &["glm-5.4", "zai/glm-5.4", "zai-coding-plan/glm-5.4"];

    /// #16149 kept glm-5.4 dollar-unpriced until the vendor published its
    /// list price (#16193, read 2026-12-21: $1.40 / $0.26 / $4.40 per MTok).
    /// Since then a glm-5.4 span carries BOTH figures side by side, never one
    /// folded into the other. 10,000 input + 1,000 cached + 2,000 output is
    /// USD 0.014 + 0.00026 + 0.0088 = 0.02306 and, at 4.6 / 1.1 / 16,
    /// (46,000 + 1,100 + 32,000) / 10,000 = 7.91 credits.
    #[test]
    fn a_glm_5_4_row_carries_both_its_dollars_and_its_credits() {
        let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
        for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
            for model in GLM_5_4_IDS {
                let attributes = pricing.attributes(&row(model, 10_000, 2_000, 1_000, 0, 0));
                assert_eq!(attributes["loom.cost.usd_estimate"], "0.023060", "{model}");
                assert_eq!(attributes["gen_ai.cost.usd_estimate"], "0.023060", "{model}");
                assert_eq!(attributes["loom.pricing.source"], pricing.source(), "{model}");
                assert_ne!(attributes["loom.pricing.source"], UNPRICED, "{model}");
                assert_eq!(attributes[PLAN_CREDITS_ESTIMATE_KEY], "7.9100", "{model}");
                assert_eq!(
                    attributes[PLAN_CREDITS_VERIFIED_ON_KEY],
                    resource_usage::PLAN_CREDITS_VERIFIED_ON,
                    "{model}"
                );
                assert_eq!(attributes.len(), 6, "{model}: {attributes:?}");
            }
        }
    }

    /// The near-misses are the models that still read as unpriced in dollars:
    /// `glm-5.4-flash` is not the flagship, and an `openai/`-qualified id is
    /// not a spelling the Z.ai rows list.
    #[test]
    fn glm_5_4_near_misses_stay_unpriced_in_dollars_and_credits_on_both_cards() {
        let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
        for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
            for model in ["glm-5.4-flash", "zai/glm-5.4-flash", "openai/glm-5.4"] {
                assert!(pricing.rates(model).is_none(), "{model} must stay unpriced");
                let attributes = pricing.attributes(&row(model, 5, 6, 7, 8, 9));
                assert_eq!(attributes["loom.pricing.source"], UNPRICED, "{model}");
                assert!(!attributes.contains_key("loom.cost.usd_estimate"), "{model}");
                assert!(!attributes.contains_key(PLAN_CREDITS_ESTIMATE_KEY), "{model}");
            }
        }
    }

    /// A cache-write token bills as uncached input — the reading the USD card
    /// takes for this vendor — so 1,000 written tokens cost what 1,000 sent
    /// ones do: 1,000 × 4.6 / 10,000 = 0.46 credits.
    #[test]
    fn a_cache_write_burns_credits_as_uncached_input() {
        let written = Pricing::with(None).attributes(&row("glm-5.4", 0, 0, 0, 500, 500));
        let uncached = Pricing::with(None).attributes(&row("glm-5.4", 1000, 0, 0, 0, 0));
        assert_eq!(written[PLAN_CREDITS_ESTIMATE_KEY], "0.4600");
        assert_eq!(written[PLAN_CREDITS_ESTIMATE_KEY], uncached[PLAN_CREDITS_ESTIMATE_KEY]);
        // ...while a cached read is far cheaper: 1,000 × 1.1 / 10,000 = 0.11.
        let cached = Pricing::with(None).attributes(&row("glm-5.4", 0, 0, 1000, 0, 0));
        assert_eq!(cached[PLAN_CREDITS_ESTIMATE_KEY], "0.1100");
    }

    /// glm-5.3 has both a list price and credit weights, so its span carries
    /// both figures side by side: 1,000 input + 1,000 output is
    /// USD 0.0014 + 0.0044 = 0.0058 and (1,000×6.9 + 1,000×24) / 10,000 = 3.09
    /// credits.
    #[test]
    fn a_glm_5_3_row_carries_both_its_dollars_and_its_credits() {
        let shipped = PricingCard::load(&shipped_asset_path()).unwrap();
        for pricing in [Pricing::with(None), Pricing::with(Some(&shipped))] {
            let attributes = pricing.attributes(&row("glm-5.3", 1000, 1000, 0, 0, 0));
            assert_eq!(attributes["loom.cost.usd_estimate"], "0.005800");
            assert_eq!(attributes["loom.pricing.source"], pricing.source());
            assert_eq!(attributes[PLAN_CREDITS_ESTIMATE_KEY], "3.0900");
            assert_eq!(attributes.len(), 6, "{attributes:?}");
        }
    }

    /// A measured zero is exported as zero for BOTH figures on a priced,
    /// weighted model — never left absent, which is the unpriced signal.
    #[test]
    fn a_zero_token_glm_5_4_row_reports_zero_dollars_and_zero_credits() {
        let attributes = Pricing::with(None).attributes(&row("glm-5.4", 0, 0, 0, 0, 0));
        assert_eq!(attributes[PLAN_CREDITS_ESTIMATE_KEY], "0.0000");
        assert_eq!(attributes["loom.cost.usd_estimate"], "0.000000", "{attributes:?}");
        assert_ne!(attributes["loom.pricing.source"], UNPRICED, "{attributes:?}");
    }

    /// The two new keys must clear the daemon-side export allowlist, or the
    /// collector contract test is the least of what hides them.
    #[test]
    fn the_plan_credit_keys_are_in_the_export_allowlist() {
        for key in [PLAN_CREDITS_ESTIMATE_KEY, PLAN_CREDITS_VERIFIED_ON_KEY] {
            assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key), "{key}");
        }
    }
}
