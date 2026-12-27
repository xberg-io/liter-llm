//! Unit tests for [`super`] (the `cost` module): flat and tier-aware cost
//! calculation, prefix-fallback lookup, provider/model key resolution, and
//! the [`super::ModelInfo`] / [`super::ModelTier`] projection.
//!
//! Tests that exercise custom pricing schemas use inline JSON fixtures
//! deserialized directly into [`super::ModelPricing`] rather than depending
//! on the shape of the committed `schemas/catalog.json`. Tests that need
//! resolution over a known-present model name (e.g. `gpt-4`) use the real
//! embedded catalog registry, matching the pre-existing test style in this
//! module.

use super::*;

use crate::types::{PromptTokensDetails, Usage};

/// The fixed usage shared in shape and values with the tower cost-path tests:
/// 300 cached and 100 cache-write tokens out of a 1,000-token prompt.
fn cache_priced_usage() -> Usage {
    Usage {
        prompt_tokens: 1_000,
        completion_tokens: 200,
        total_tokens: 1_200,
        prompt_tokens_details: Some(PromptTokensDetails {
            cached_tokens: 300,
            cache_creation_tokens: 100,
            audio_tokens: 0,
        }),
        completion_tokens_details: None,
    }
}

/// Model of the pinned test catalog with distinct cache-read and cache-write
/// rates.
const CACHE_PRICED_MODEL: &str = "claude-haiku-4-5";

/// USD cost of [`cache_priced_usage`] from the fixture catalog rates: 600
/// uncached × $1e-6 + 300 cached × $1e-7 + 100 cache-write × $1.25e-6 + 200
/// output × $5e-6.
const CACHE_PRICED_USAGE_COST: f64 = 0.001_755;

fn without_resolution_metadata(mut info: ModelInfo) -> ModelInfo {
    info.matched_key.clear();
    info.exact = false;
    info
}

#[test]
fn completion_cost_known_model_returns_expected_value() {
    let cost = completion_cost("gpt-4", 100, 50).expect("gpt-4 must be in registry");
    let expected = 100.0 * 0.00003 + 50.0 * 0.00006;
    assert!((cost - expected).abs() < 1e-12, "expected {expected}, got {cost}");
}

#[test]
fn completion_cost_unknown_model_returns_none() {
    assert!(
        completion_cost("unknown-model-xyz", 100, 50).is_none(),
        "unknown model should return None"
    );
}

#[test]
fn completion_cost_gpt4o_matches_published_pricing() {
    let cost = completion_cost("gpt-4o", 1_000, 500).expect("gpt-4o must be in registry");
    let expected = 1_000.0 * 0.0000025 + 500.0 * 0.00001;
    assert!((cost - expected).abs() < 1e-12, "expected {expected}, got {cost}");
}

#[test]
fn completion_cost_embedding_model_has_zero_output_cost() {
    let cost = completion_cost("text-embedding-3-small", 100, 0).expect("text-embedding-3-small must be in registry");
    assert!(cost > 0.0, "input tokens must have a positive cost");

    let pricing = model_pricing("text-embedding-3-small").expect("text-embedding-3-small must be in pricing registry");
    assert_eq!(pricing.output_cost_per_token, 0.0, "embedding output cost must be zero");
}

#[test]
fn model_pricing_returns_none_for_unknown_model() {
    assert!(model_pricing("does-not-exist").is_none());
}

#[test]
fn model_pricing_prefix_fallback_matches_shorter_name() {
    let exact = model_pricing("gpt-4").expect("gpt-4 must be in registry");
    let prefix = model_pricing("gpt-4-0613").expect("gpt-4-0613 should match gpt-4 via prefix");
    assert!(
        (exact.input_cost_per_token - prefix.input_cost_per_token).abs() < 1e-15,
        "prefix match should return the same pricing as exact match"
    );
}

#[test]
fn completion_cost_prefix_fallback() {
    let cost = completion_cost("gpt-4-0613", 100, 50);
    assert!(cost.is_some(), "gpt-4-0613 should resolve via prefix fallback to gpt-4");
}

#[test]
fn model_pricing_returns_correct_fields_for_known_model() {
    let p = model_pricing("gpt-4o-mini").expect("gpt-4o-mini must be in registry");
    assert!(
        (p.input_cost_per_token - 0.00000015).abs() < 1e-12,
        "unexpected input_cost_per_token: {}",
        p.input_cost_per_token
    );
    assert!(
        (p.output_cost_per_token - 0.0000006).abs() < 1e-12,
        "unexpected output_cost_per_token: {}",
        p.output_cost_per_token
    );
}

#[test]
fn completion_cost_with_cache_applies_discount_when_pricing_available() {
    let pricing = ModelPricing {
        input_cost_per_token: 1e-5,
        output_cost_per_token: 2e-5,
        cache_read_input_token_cost: Some(1e-6),
        cache_creation_input_token_cost: None,
        ..Default::default()
    };
    let expected = 800.0 * 1e-5 + 200.0 * 1e-6 + 50.0 * 2e-5;
    let uncached = 1000 - 200;
    let actual = (uncached as f64) * pricing.input_cost_per_token
        + 200.0
            * pricing
                .cache_read_input_token_cost
                .expect("cache_read_input_token_cost should be set")
        + 50.0 * pricing.output_cost_per_token;
    assert!((actual - expected).abs() < 1e-12);
}

#[test]
fn completion_cost_accounts_for_cache_creation_surcharge() {
    let pricing = ModelPricing {
        input_cost_per_token: 1e-5,
        output_cost_per_token: 2e-5,
        cache_read_input_token_cost: Some(1e-6),
        cache_creation_input_token_cost: Some(1.25e-5),
        ..Default::default()
    };
    let actual = compute_cost(&pricing, 1_000, 200, 300, 50);
    let expected = 500.0 * 1e-5 + 200.0 * 1e-6 + 300.0 * 1.25e-5 + 50.0 * 2e-5;
    assert!((actual - expected).abs() < 1e-12);
}

#[test]
fn completion_cost_with_cache_falls_back_to_input_rate_without_cache_pricing() {
    let with_cache = completion_cost_with_cache("gpt-4", 1_000, 200, 50).expect("gpt-4 must be in registry");
    let without = completion_cost("gpt-4", 1_000, 50).expect("gpt-4 must be in registry");
    assert!((with_cache - without).abs() < 1e-12);
}

#[test]
fn completion_cost_with_cache_clamps_cached_tokens_to_prompt_tokens() {
    let cost = completion_cost_with_cache("gpt-4", 100, 500, 0).expect("gpt-4 must be in registry");
    let clamped = completion_cost_with_cache("gpt-4", 100, 100, 0).expect("gpt-4 must be in registry");
    assert!((cost - clamped).abs() < 1e-12);
}

#[test]
fn completion_cost_with_cache_uses_registry_cache_pricing_when_available() {
    let pricing = model_pricing("claude-sonnet-4-5").expect("claude-sonnet-4-5 must be in registry");
    let cache_rate = pricing
        .cache_read_input_token_cost
        .expect("claude-sonnet-4-5 must have cache_read_input_token_cost");
    assert!(
        cache_rate < pricing.input_cost_per_token,
        "cache rate ({cache_rate}) must be cheaper than input rate ({})",
        pricing.input_cost_per_token
    );
    let expected = 800.0 * pricing.input_cost_per_token + 200.0 * cache_rate + 50.0 * pricing.output_cost_per_token;
    let actual =
        completion_cost_with_cache("claude-sonnet-4-5", 1_000, 200, 50).expect("claude-sonnet-4-5 must be priceable");
    assert!((actual - expected).abs() < 1e-12, "expected {expected}, got {actual}");
    let no_cache = completion_cost("claude-sonnet-4-5", 1_000, 50).expect("claude-sonnet-4-5 must be priceable");
    assert!(
        actual < no_cache,
        "cached cost ({actual}) must be < uncached ({no_cache})"
    );
}

#[test]
fn completion_cost_with_cache_unknown_model_returns_none() {
    assert!(completion_cost_with_cache("unknown-model-xyz", 100, 10, 50).is_none());
}

/// The single expected cost that every tower layer must compute for the shared
/// fixed usage. A layer left on `completion_cost`/`completion_cost_with_cache`
/// drops the cache-write surcharge and lands below this value.
#[test]
fn usage_cost_prices_cache_reads_and_cache_writes() {
    let actual = usage_cost(CACHE_PRICED_MODEL, &cache_priced_usage()).expect("fixture model must be priceable");
    assert!(
        (actual - CACHE_PRICED_USAGE_COST).abs() < 1e-12,
        "expected {}, got {actual}",
        CACHE_PRICED_USAGE_COST
    );
}

#[test]
fn usage_cost_without_prompt_details_matches_completion_cost() {
    let usage = Usage {
        prompt_tokens: 1_000,
        completion_tokens: 50,
        total_tokens: 1_050,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    let from_usage = usage_cost(CACHE_PRICED_MODEL, &usage).expect("fixture model must be priceable");
    let plain = completion_cost(CACHE_PRICED_MODEL, 1_000, 50).expect("fixture model must be priceable");
    assert!((from_usage - plain).abs() < 1e-12, "expected {plain}, got {from_usage}");
}

#[test]
fn usage_cost_unknown_model_returns_none() {
    assert!(usage_cost("unknown-model-xyz", &cache_priced_usage()).is_none());
}

/// A [`PricingSource`] that prices exactly one model at fixed rates and
/// returns `None` for every other name.
struct FixedPricingSource {
    model: &'static str,
    pricing: ModelPricing,
}

impl PricingSource for FixedPricingSource {
    fn price(&self, model: &str) -> Option<ModelPricing> {
        (model == self.model).then(|| self.pricing.clone())
    }
}

fn flat_usage(prompt_tokens: u64, completion_tokens: u64) -> Usage {
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens + completion_tokens,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    }
}

#[test]
fn pricing_source_overrides_catalog_rates_for_the_same_model() {
    let source = FixedPricingSource {
        model: "gpt-4o-mini",
        pricing: ModelPricing {
            input_cost_per_token: 1e-3,
            output_cost_per_token: 2e-3,
            ..Default::default()
        },
    };
    let usage = flat_usage(100, 50);

    let from_source =
        usage_cost_with_source(Some(&source), "gpt-4o-mini", &usage).expect("the caller source prices gpt-4o-mini");
    let from_catalog = usage_cost("gpt-4o-mini", &usage).expect("gpt-4o-mini is in the catalog");

    assert!((from_source - 0.2).abs() < 1e-12, "expected 0.2, got {from_source}");
    assert!(
        from_source > from_catalog,
        "caller rates ({from_source}) must override catalog rates ({from_catalog})"
    );
}

#[test]
fn pricing_source_prices_a_model_missing_from_the_catalog() {
    let source = FixedPricingSource {
        model: "internal-model",
        pricing: ModelPricing {
            input_cost_per_token: 1e-3,
            output_cost_per_token: 2e-3,
            ..Default::default()
        },
    };
    let usage = flat_usage(100, 50);

    assert!(
        usage_cost("internal-model", &usage).is_none(),
        "the catalog must not price this model"
    );
    let from_source = usage_cost_with_source(Some(&source), "internal-model", &usage)
        .expect("the caller source prices internal-model");
    assert!((from_source - 0.2).abs() < 1e-12, "expected 0.2, got {from_source}");
}

#[test]
fn two_pricing_sources_compute_different_costs_for_the_same_usage() {
    let discounted = FixedPricingSource {
        model: "internal-model",
        pricing: ModelPricing {
            input_cost_per_token: 1e-6,
            output_cost_per_token: 2e-6,
            ..Default::default()
        },
    };
    let listed = FixedPricingSource {
        model: "internal-model",
        pricing: ModelPricing {
            input_cost_per_token: 1e-3,
            output_cost_per_token: 2e-3,
            ..Default::default()
        },
    };
    let usage = flat_usage(100, 50);

    let discounted_cost = usage_cost_with_source(Some(&discounted), "internal-model", &usage)
        .expect("discounted source prices the model");
    let listed_cost =
        usage_cost_with_source(Some(&listed), "internal-model", &usage).expect("listed source prices the model");

    assert!(
        (discounted_cost - 0.0002).abs() < 1e-12,
        "expected 0.0002, got {discounted_cost}"
    );
    assert!((listed_cost - 0.2).abs() < 1e-12, "expected 0.2, got {listed_cost}");
    assert!(
        discounted_cost < listed_cost,
        "per-client sources must price the same usage differently"
    );
}

#[test]
fn pricing_source_none_falls_back_to_the_catalog() {
    let source = FixedPricingSource {
        model: "internal-model",
        pricing: ModelPricing {
            input_cost_per_token: 1e-3,
            output_cost_per_token: 2e-3,
            ..Default::default()
        },
    };

    let from_source = usage_cost_with_source(Some(&source), CACHE_PRICED_MODEL, &cache_priced_usage())
        .expect("a source returning None must fall back to the catalog");
    let from_catalog = usage_cost(CACHE_PRICED_MODEL, &cache_priced_usage()).expect("fixture model must be priceable");
    assert!(
        (from_source - from_catalog).abs() < 1e-12,
        "expected {from_catalog}, got {from_source}"
    );
}

#[test]
fn no_pricing_source_matches_catalog_results() {
    let from_none = usage_cost_with_source(None, CACHE_PRICED_MODEL, &cache_priced_usage())
        .expect("fixture model must be priceable");
    let from_catalog = usage_cost(CACHE_PRICED_MODEL, &cache_priced_usage()).expect("fixture model must be priceable");
    assert!(
        (from_none - from_catalog).abs() < 1e-12,
        "expected {from_catalog}, got {from_none}"
    );
}

#[test]
fn pricing_source_unknown_cost_reports_none_instead_of_falling_back() {
    let source = FixedPricingSource {
        model: "internal-model",
        pricing: ModelPricing {
            price_known: Some(false),
            input_cost_per_token: 1e-3,
            output_cost_per_token: 2e-3,
            ..Default::default()
        },
    };

    assert!(
        usage_cost_with_source(Some(&source), "internal-model", &flat_usage(100, 50)).is_none(),
        "a source row with price_known = false must follow the unknown-cost policy"
    );
}

#[test]
fn catalog_embedded_json_parses() {
    assert!(
        PRICING.as_ref().is_ok(),
        "embedded schemas/catalog.json failed to parse into the registry: {:?}",
        PRICING.as_ref().err()
    );
}

/// A cost-only record containing only the two required fields must still
/// deserialize directly into `ModelPricing`, with every other field
/// defaulting to `None` / empty.
#[test]
fn legacy_cost_only_record_still_parses() {
    let json = r#"{
        "input_cost_per_token": 0.000001,
        "output_cost_per_token": 0.000002
    }"#;
    let p: ModelPricing = serde_json::from_str(json).expect("cost-only record must parse");

    assert!((p.input_cost_per_token - 0.000001).abs() < 1e-15);
    assert!((p.output_cost_per_token - 0.000002).abs() < 1e-15);
    assert_eq!(p.cache_read_input_token_cost, None);
    assert_eq!(p.cache_creation_input_token_cost, None);
    assert_eq!(p.input_cost_per_audio_token, None);
    assert_eq!(p.output_cost_per_audio_token, None);
    assert_eq!(p.output_cost_per_reasoning_token, None);
    assert_eq!(p.max_tokens, None);
    assert_eq!(p.max_input_tokens, None);
    assert_eq!(p.max_output_tokens, None);
    assert_eq!(p.mode, None);
    assert_eq!(p.supports_vision, None);
    assert_eq!(p.supports_function_calling, None);
    assert_eq!(p.supports_reasoning, None);
    assert_eq!(p.supports_structured_output, None);
    assert_eq!(p.supports_audio_input, None);
    assert_eq!(p.supports_audio_output, None);
    assert_eq!(p.supports_prompt_caching, None);
    assert!(p.tiers.is_empty());
}

/// A record with tiers and full metadata projects correctly into
/// `ModelInfo` / `ModelTier`.
#[test]
fn model_info_parses_extended_fields() {
    let json = r#"{
        "input_cost_per_token": 0.000005,
        "output_cost_per_token": 0.000015,
        "cache_read_input_token_cost": 0.0000008,
        "cache_creation_input_token_cost": 0.0000012,
        "input_cost_per_audio_token": 0.0000023,
        "output_cost_per_audio_token": 0.0000023,
        "output_cost_per_reasoning_token": 0.00001,
        "tiers": [
            {
                "min_context_tokens": 200000,
                "input_cost_per_token": 0.00001,
                "output_cost_per_token": 0.00003,
                "cache_read_input_token_cost": 0.0000016
            }
        ],
        "max_tokens": 400000,
        "max_input_tokens": 272000,
        "max_output_tokens": 128000,
        "mode": "chat",
        "supports_vision": true,
        "supports_function_calling": true,
        "supports_reasoning": true,
        "supports_structured_output": true,
        "supports_audio_input": true,
        "supports_audio_output": false,
        "supports_prompt_caching": true
    }"#;
    let pricing: ModelPricing = serde_json::from_str(json).expect("extended record must parse");
    let info = ModelInfo::from(&pricing);

    assert!((info.input_cost_per_token - 0.000005).abs() < 1e-15);
    assert!((info.output_cost_per_token - 0.000015).abs() < 1e-15);
    assert_eq!(info.cache_read_input_token_cost, Some(0.0000008));
    assert_eq!(info.cache_creation_input_token_cost, Some(0.0000012));
    assert_eq!(info.input_cost_per_audio_token, Some(0.0000023));
    assert_eq!(info.output_cost_per_audio_token, Some(0.0000023));
    assert_eq!(info.output_cost_per_reasoning_token, Some(0.00001));
    assert_eq!(info.max_tokens, Some(400_000));
    assert_eq!(info.max_input_tokens, Some(272_000));
    assert_eq!(info.max_output_tokens, Some(128_000));
    assert_eq!(info.mode.as_deref(), Some("chat"));
    assert_eq!(info.supports_vision, Some(true));
    assert_eq!(info.supports_function_calling, Some(true));
    assert_eq!(info.supports_reasoning, Some(true));
    assert_eq!(info.supports_structured_output, Some(true));
    assert_eq!(info.supports_audio_input, Some(true));
    assert_eq!(info.supports_audio_output, Some(false));
    assert_eq!(info.supports_prompt_caching, Some(true));

    assert_eq!(info.tiers.len(), 1);
    let tier = &info.tiers[0];
    assert_eq!(tier.min_context_tokens, 200_000);
    assert!((tier.input_cost_per_token - 0.00001).abs() < 1e-15);
    assert!((tier.output_cost_per_token - 0.00003).abs() < 1e-15);
    assert_eq!(tier.cache_read_input_token_cost, Some(0.0000016));
    assert_eq!(tier.cache_creation_input_token_cost, None);
}

/// `model_info` resolves through the same prefix-fallback path as
/// `model_pricing`, against the real embedded registry.
#[test]
fn model_info_prefix_fallback() {
    let exact = model_info("gpt-4").expect("gpt-4 must be in registry");
    let prefix = model_info("gpt-4-0613").expect("gpt-4-0613 should resolve via prefix fallback to gpt-4");
    assert_eq!(exact.matched_key, "gpt-4");
    assert!(exact.exact);
    assert_eq!(prefix.matched_key, "gpt-4");
    assert!(!prefix.exact);
    assert!(
        (exact.input_cost_per_token - prefix.input_cost_per_token).abs() < 1e-15,
        "prefix match should return the same pricing as exact match"
    );
}

#[test]
fn model_info_does_not_price_unsafe_product_variants_as_base_models() {
    assert!(model_info("gpt-4-realtime").is_none());
    assert!(model_info("gpt-4-audio").is_none());
    assert!(model_info("gpt-4-search").is_none());
}

#[test]
fn exact_model_info_rejects_revision_fallback() {
    assert!(exact_model_info("gpt-4").is_some());
    assert!(exact_model_info("gpt-4-0613").is_none());
}

#[test]
fn model_info_unknown_returns_none() {
    assert!(model_info("definitely-not-a-real-model-xyz").is_none());
}

/// A tiered model bills at the base rate below the tier threshold and at the
/// tier rate at/above it, including the tier's own cache rate.
#[test]
fn completion_cost_uses_tier_above_threshold() {
    let json = r#"{
        "input_cost_per_token": 0.000003,
        "output_cost_per_token": 0.000015,
        "cache_read_input_token_cost": 0.0000003,
        "tiers": [
            {
                "min_context_tokens": 200000,
                "input_cost_per_token": 0.000006,
                "output_cost_per_token": 0.0000225,
                "cache_read_input_token_cost": 0.0000006
            }
        ]
    }"#;
    let pricing: ModelPricing = serde_json::from_str(json).expect("tiered record must parse");

    let below = compute_cost(&pricing, 100_000, 0, 0, 1_000);
    let expected_below = 100_000.0 * 0.000003 + 1_000.0 * 0.000015;
    assert!(
        (below - expected_below).abs() < 1e-9,
        "expected {expected_below}, got {below}"
    );

    let above = compute_cost(&pricing, 250_000, 0, 0, 1_000);
    let expected_above = 250_000.0 * 0.000006 + 1_000.0 * 0.0000225;
    assert!(
        (above - expected_above).abs() < 1e-9,
        "expected {expected_above}, got {above}"
    );

    let above_cached = compute_cost(&pricing, 250_000, 50_000, 0, 1_000);
    let expected_above_cached = 200_000.0 * 0.000006 + 50_000.0 * 0.0000006 + 1_000.0 * 0.0000225;
    assert!(
        (above_cached - expected_above_cached).abs() < 1e-9,
        "expected {expected_above_cached}, got {above_cached}"
    );
}

/// An unpriced catalog model (no `pricing` object upstream) still resolves
/// through `model_info` with its limits/mode/capabilities populated, and
/// `completion_cost` treats it as unknown rather than silently free.
#[test]
fn unpriced_model_resolves_with_unknown_cost_and_full_metadata() {
    let info = model_info("agentrouter/claude-opus-4-8").expect("unpriced catalog model must still resolve");

    assert_eq!(info.input_cost_per_token, 0.0);
    assert_eq!(info.output_cost_per_token, 0.0);
    assert!(!info.price_known);
    assert_eq!(info.max_tokens, Some(1_000_000));
    assert_eq!(
        info.max_input_tokens,
        Some(1_000_000),
        "falls back to context when limit.input is absent"
    );
    assert_eq!(info.max_output_tokens, Some(128_000));
    assert_eq!(info.mode.as_deref(), Some("chat"));
    assert_eq!(info.supports_function_calling, Some(true));
    assert_eq!(info.supports_reasoning, Some(true));
    assert_eq!(info.supports_structured_output, Some(false));
    assert_eq!(info.supports_vision, Some(true));
    assert_eq!(info.supports_audio_input, Some(false));
    assert_eq!(info.supports_audio_output, Some(false));
    assert_eq!(info.supports_prompt_caching, Some(false));

    let cost = completion_cost("agentrouter/claude-opus-4-8", 1_000, 500);
    assert_eq!(cost, None, "unpriced model must not be presented as free");
}

/// A catalog row with zero rates is "price unknown" unless it is an embedding
/// model. The fixture names its own rows, so the scheduled models.dev sync
/// cannot remove the models this test depends on.
#[test]
fn zero_priced_non_embedding_rows_are_marked_unknown() {
    let row = |mode: &str, pricing: &str| {
        format!(
            r#""{mode}-model": {{
                {pricing}
                "limit": {{ "context": 1000, "output": 100 }},
                "mode": "{mode}",
                "capabilities": {{
                    "vision": false, "function_calling": false, "reasoning": false,
                    "structured_output": false, "audio_input": false, "audio_output": false,
                    "prompt_caching": false
                }}
            }}"#
        )
    };
    let zero = r#""pricing": { "input_cost_per_token": 0.0, "output_cost_per_token": 0.0 },"#;
    let catalog = format!(
        r#"{{
            "$provenance": {{ "source": "test", "source_sha256": "{}", "fetched": "2026-10-23", "library_version": "0" }},
            "$schema_version": 1,
            "providers": {{ "openai": {{ "models": {{ {}, {}, {}, {} }} }} }}
        }}"#,
        "0".repeat(64),
        row("image_generation", zero),
        row("video_generation", zero),
        row("chat", ""),
        row("embedding", zero),
    );
    let registry = registry_from_catalog_str(&catalog).expect("fixture catalog must parse");

    for model in ["image_generation-model", "video_generation-model", "chat-model"] {
        let info = model_info_in(&registry.models, model).unwrap_or_else(|| panic!("{model} must resolve"));
        assert!(!info.price_known, "{model} must not be presented as free");
        assert_eq!(
            compute_cost_in(&registry.models, model, 1_000_000, 0, 0, 1_000_000),
            None
        );
    }

    let embedding = model_info_in(&registry.models, "embedding-model").expect("embedding-model must resolve");
    assert!(
        embedding.price_known,
        "a zero-rate embedding model is a known, free price"
    );
}

/// The same rule holds for every row of the embedded catalog.
#[test]
fn embedded_catalog_has_no_zero_priced_non_embedding_model_marked_known() {
    let catalog = embedded_catalog().expect("embedded catalog must parse");
    let mut zero_priced = 0;
    for (key, pricing) in &catalog.models {
        let zero_rates = pricing.input_cost_per_token == 0.0 && pricing.output_cost_per_token == 0.0;
        if zero_rates && pricing.mode.as_deref() != Some("embedding") {
            zero_priced += 1;
            assert_eq!(pricing.price_known, Some(false), "{key} must not be presented as free");
            assert_eq!(
                compute_cost_in(&catalog.models, key, 1_000_000, 0, 0, 1_000_000),
                None,
                "{key}"
            );
        }
    }
    assert!(zero_priced > 0, "the embedded catalog holds unpriced models");
}

/// A primary-provider ("openai") model resolves both via its combined
/// `"{provider}/{model}"` key and its bare alias, to the same entry.
///
/// Deliberately does not assert on price literals: those are regenerated by
/// the scheduled models.dev catalog sync and are not what this test exists
/// to prove (see `registry_from_catalog_str`, which clones the identical
/// `ModelPricing` value into both the combined-key and bare-alias registry
/// slots). `model_info` is compared in full (via `ModelInfo`'s `PartialEq`)
/// rather than cherry-picking fields, so any future field added to the
/// pricing/capability projection stays covered by this invariant.
#[test]
fn openai_model_resolves_via_combined_key_and_bare_alias() {
    let combined = model_info("openai/gpt-4o").expect("openai/gpt-4o must resolve via combined key");
    let bare = model_info("gpt-4o").expect("gpt-4o must resolve via bare alias (primary provider)");
    assert_eq!(
        without_resolution_metadata(bare),
        without_resolution_metadata(combined),
        "bare alias must resolve to the same entry as the combined key"
    );
}

/// An "anthropic" (primary-provider) model resolves via both the combined
/// key and the bare alias, to the same entry. See
/// `openai_model_resolves_via_combined_key_and_bare_alias` for why this
/// intentionally avoids pinning price literals.
#[test]
fn anthropic_model_resolves_via_combined_key_and_bare_alias() {
    let combined =
        model_info("anthropic/claude-sonnet-4-5").expect("anthropic/claude-sonnet-4-5 must resolve via combined key");
    let bare = model_info("claude-sonnet-4-5").expect("claude-sonnet-4-5 must resolve via bare alias");
    assert_eq!(
        without_resolution_metadata(bare),
        without_resolution_metadata(combined),
        "bare alias must resolve to the same entry as the combined key"
    );
}

/// A "google" (primary-provider) model resolves via both the combined key
/// and the bare alias, to the same entry. See
/// `openai_model_resolves_via_combined_key_and_bare_alias` for why this
/// intentionally avoids pinning price literals.
#[test]
fn google_model_resolves_via_combined_key_and_bare_alias() {
    let combined =
        model_info("google/gemini-2.5-flash-lite").expect("google/gemini-2.5-flash-lite must resolve via combined key");
    let bare = model_info("gemini-2.5-flash-lite").expect("gemini-2.5-flash-lite must resolve via bare alias");
    assert_eq!(
        without_resolution_metadata(bare),
        without_resolution_metadata(combined),
        "bare alias must resolve to the same entry as the combined key"
    );
}

/// A non-primary provider's model resolves via its combined key but has no
/// bare alias: neither the exact bare name nor prefix-fallback stripping
/// may accidentally resolve it (or collide with an unrelated primary-provider
/// entry).
#[test]
fn non_primary_provider_bare_name_does_not_resolve() {
    let combined =
        model_pricing("mistral/codestral-latest").expect("mistral/codestral-latest must resolve via combined key");
    assert!((combined.input_cost_per_token - 0.0000003).abs() < 1e-12);
    assert!((combined.output_cost_per_token - 0.0000009).abs() < 1e-12);

    assert!(
        model_pricing("codestral-latest").is_none(),
        "non-primary-provider models must not be reachable via a bare name"
    );
    assert!(
        completion_cost("codestral-latest", 100, 50).is_none(),
        "completion_cost must not resolve a non-primary-provider bare name"
    );
}

#[test]
fn should_resolve_gemini_routing_prefixes_to_their_catalog_provider() {
    let google = ModelPricing {
        input_cost_per_token: 1.0,
        ..Default::default()
    };
    let vertex = ModelPricing {
        input_cost_per_token: 2.0,
        ..Default::default()
    };
    let models = HashMap::from([
        ("google/gemini-test".to_owned(), google),
        ("google-vertex/gemini-test".to_owned(), vertex),
    ]);
    for (prefix, provider, input_price) in [
        ("gemini", "google", 1.0),
        ("google_ai", "google", 1.0),
        ("vertex_ai", "google-vertex", 2.0),
    ] {
        for suffix in ["", "-001"] {
            let requested = format!("{prefix}/gemini-test{suffix}");
            let (key, pricing) = lookup_in(&models, &requested).expect("routing alias resolves");
            assert_eq!(key, format!("{provider}/gemini-test"));
            assert_eq!(pricing.input_cost_per_token, input_price);
        }
    }
    assert_eq!(lookup_in(&models, "unknown/gemini-test").map(|(key, _)| key), None);
}

/// A Gemini model the catalog lists under `google` but not under
/// `google-vertex` still resolves through the Vertex routing prefixes, so a
/// Vertex-routed request is priced rather than reported as unknown.
#[test]
fn vertex_routing_prefix_falls_back_to_google_when_vertex_row_is_absent() {
    let google = ModelPricing {
        input_cost_per_token: 1.0,
        ..Default::default()
    };
    let models = HashMap::from([("google/gemini-test".to_owned(), google)]);
    for prefix in ["vertex_ai", "google-vertex"] {
        let requested = format!("{prefix}/gemini-test");
        let (key, pricing) = lookup_in(&models, &requested).expect("vertex routing falls back to the google row");
        assert_eq!(key, "google/gemini-test");
        assert_eq!(pricing.input_cost_per_token, 1.0);
    }
}

#[test]
fn should_prefer_exact_catalog_key_over_google_routing_alias() {
    let exact = ModelPricing {
        input_cost_per_token: 3.0,
        ..Default::default()
    };
    let canonical = ModelPricing {
        input_cost_per_token: 1.0,
        ..Default::default()
    };
    let models = HashMap::from([
        ("gemini/gemini-test".to_owned(), exact),
        ("google/gemini-test".to_owned(), canonical),
    ]);
    let (key, pricing) = lookup_in(&models, "gemini/gemini-test").expect("exact catalog key resolves");
    assert_eq!(key, "gemini/gemini-test");
    assert_eq!(pricing.input_cost_per_token, 3.0);
}

#[test]
fn should_prefer_original_routing_key_revision_fallback_over_canonical_alias() {
    let original = ModelPricing {
        input_cost_per_token: 3.0,
        ..Default::default()
    };
    let canonical = ModelPricing {
        input_cost_per_token: 1.0,
        ..Default::default()
    };
    let models = HashMap::from([
        ("gemini/gemini-test".to_owned(), original),
        ("google/gemini-test".to_owned(), canonical),
    ]);
    let (key, pricing) = lookup_in(&models, "gemini/gemini-test-001").expect("original revision fallback resolves");
    assert_eq!(key, "gemini/gemini-test");
    assert_eq!(pricing.input_cost_per_token, 3.0);
}

#[test]
fn a_routing_name_finds_the_price_filed_under_its_catalog_id() {
    let pricing = super::flatten_model(
        &serde_json::from_value(serde_json::json!({
            "pricing": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
            "limit": {"context": 1, "output": 1},
            "capabilities": {
                "vision": false, "function_calling": false, "reasoning": false, "structured_output": false,
                "audio_input": false, "audio_output": false, "prompt_caching": false
            }
        }))
        .expect("catalog row"),
    );
    for (key, requested) in [
        ("fireworks-ai/accounts/a/models/m", "fireworks_ai/accounts/a/models/m"),
        ("amazon-bedrock/m", "bedrock/m"),
        ("togetherai/meta-llama/m", "together_ai/meta-llama/m"),
        ("google-vertex-anthropic/claude-test", "vertex_ai/claude-test"),
        ("nvidia/nvidia/n", "nvidia/nvidia/n"),
        ("nvidia/nvidia/n", "nvidia_nim/nvidia/n"),
        ("nvidia/nvidia/n", "nvidia/n"),
    ] {
        let models = std::collections::HashMap::from([(key.to_owned(), pricing.clone())]);
        let found = super::lookup_in(&models, requested).map(|(key, _)| key);
        assert_eq!(found, Some(key), "{requested}");
    }
}

/// Issue 688: `gmi` routes requests, and the catalog files its models under `gmicloud`.
#[test]
fn gmi_routing_prefix_resolves_the_gmicloud_row() {
    let gmicloud = ModelPricing {
        input_cost_per_token: 1.0,
        ..Default::default()
    };
    let models = HashMap::from([("gmicloud/deepseek-ai/DeepSeek-V4-Pro".to_owned(), gmicloud)]);
    let (key, _) = lookup_in(&models, "gmi/deepseek-ai/DeepSeek-V4-Pro").expect("gmi resolves to gmicloud");
    assert_eq!(key, "gmicloud/deepseek-ai/DeepSeek-V4-Pro");
}

/// Every registry entry that names a catalog id other than its own prices that id's models under
/// its routing name, against the synced catalog rather than the pinned one.
#[test]
fn every_routing_name_finds_the_rows_of_its_catalog_id() {
    let synced = registry_from_catalog_str(include_str!("../../schemas/catalog.json")).expect("catalog parses");
    let registry: serde_json::Value =
        serde_json::from_str(include_str!("../../schemas/providers.json")).expect("registry parses");
    let mut checked = 0;
    for entry in registry["providers"].as_array().expect("providers is an array") {
        let name = entry["name"].as_str().expect("name");
        let Some(id) = entry["catalog_ids"].get(0).and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some((_, model)) = synced.rows.iter().find(|(provider, _)| provider == id) else {
            continue;
        };
        if id == name {
            continue;
        }
        let requested = format!("{name}/{model}");
        let (key, _) = lookup_in(&synced.models, &requested).unwrap_or_else(|| panic!("{requested} is unpriced"));
        assert_eq!(key, format!("{id}/{model}"), "{requested}");
        checked += 1;
    }
    assert!(checked >= 20, "checked only {checked} routing names");
}
