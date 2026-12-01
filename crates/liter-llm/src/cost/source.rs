//! Caller-supplied pricing for cost accounting.
//!
//! [`PricingSource`] lets a client price negotiated rates, internal deployment
//! prices or models the embedded catalog does not know. Resolution consults the
//! source first and falls back to the active catalog, so a `None` answer keeps
//! the catalog's behaviour unchanged.

use super::{ModelPricing, compute_cost, compute_cost_in, lookup_in, with_active_registry};
use crate::types::Usage;

/// A source of per-token pricing for cost accounting.
///
/// Cost, budget and rate-limit layers consult a source before the embedded
/// catalog, so a caller can apply negotiated rates, internal deployment prices
/// or prices for models the catalog does not know. Returning `None` falls back
/// to the catalog (and any installed runtime overlay), which keeps the default
/// behaviour unchanged.
///
/// `price` runs on the hot path, once per priced response: it must be
/// synchronous and cheap. A source whose prices live in a remote service should
/// refresh them in the background and answer from memory.
#[cfg_attr(alef, alef(skip))]
pub trait PricingSource: Send + Sync + 'static {
    /// Return pricing for `model`, or `None` to use the catalog.
    fn price(&self, model: &str) -> Option<ModelPricing>;
}

/// The default [`PricingSource`]: the embedded catalog plus any installed
/// runtime overlay.
struct CatalogPricingSource;

impl PricingSource for CatalogPricingSource {
    fn price(&self, model: &str) -> Option<ModelPricing> {
        with_active_registry(|reg| {
            // ~keep A row marked `price_known: false` reports no price; returning it would
            // ~keep end the registry walk (overlay first, then embedded) and turn a model the
            // ~keep embedded catalog prices into an unknown cost. Returning `None` lets the
            // ~keep walk fall through to the embedded row, as `compute_cost_in` already does.
            lookup_in(reg, model)
                .filter(|(_, pricing)| pricing.price_known != Some(false))
                .map(|(_, pricing)| pricing.clone())
        })
    }
}

/// Resolve pricing for `model` from `source`, falling back to the active
/// catalog when the source returns `None` or no source is supplied.
#[must_use]
fn pricing_for(source: Option<&dyn PricingSource>, model: &str) -> Option<ModelPricing> {
    source
        .and_then(|source| source.price(model))
        .or_else(|| CatalogPricingSource.price(model))
}

/// Whether pricing resolves for `model`, through `source` or the active
/// catalog.
///
/// A row whose [`ModelPricing::price_known`] is `Some(false)` resolves to no
/// price, the same unknown-cost result as a catalog miss.
#[cfg(feature = "tower")]
pub(crate) fn model_is_priced(source: Option<&dyn PricingSource>, model: &str) -> bool {
    pricing_for(source, model).is_some_and(|pricing| pricing.price_known != Some(false))
}

/// [`completion_cost_with_cache_details`][super::completion_cost_with_cache_details],
/// factored over an optional [`PricingSource`].
pub(super) fn compute_cost_for(
    source: Option<&dyn PricingSource>,
    model: &str,
    prompt_tokens: u64,
    cached_tokens: u64,
    cache_creation_tokens: u64,
    completion_tokens: u64,
) -> Option<f64> {
    match source {
        None => with_active_registry(|reg| {
            compute_cost_in(
                reg,
                model,
                prompt_tokens,
                cached_tokens,
                cache_creation_tokens,
                completion_tokens,
            )
        }),
        Some(source) => {
            let pricing = pricing_for(Some(source), model)?;
            cost_from_pricing(
                &pricing,
                prompt_tokens,
                cached_tokens,
                cache_creation_tokens,
                completion_tokens,
            )
        }
    }
}

/// Calculate completion cost including both prompt-cache reads and writes,
/// pricing through `source` first and falling back to the active catalog.
fn completion_cost_with_cache_details_with_source(
    source: Option<&dyn PricingSource>,
    model: &str,
    prompt_tokens: u64,
    cached_tokens: u64,
    cache_creation_tokens: u64,
    completion_tokens: u64,
) -> Option<f64> {
    compute_cost_for(
        source,
        model,
        prompt_tokens,
        cached_tokens,
        cache_creation_tokens,
        completion_tokens,
    )
}

/// Calculate the estimated cost of a [`Usage`] block, pricing through `source`
/// first and falling back to the active catalog.
///
/// `source` is the client's [`PricingSource`], so two clients that supply
/// different sources price the same model and usage differently. When the
/// source returns `None`, or no source is supplied, resolution is identical to
/// [`usage_cost`][super::usage_cost]; a source price with
/// [`ModelPricing::price_known`] set to `Some(false)` yields `None`, the same
/// unknown-cost result as a catalog miss.
#[cfg_attr(alef, alef(skip))]
#[must_use]
pub fn usage_cost_with_source(source: Option<&dyn PricingSource>, model: &str, usage: &Usage) -> Option<f64> {
    let details = usage.prompt_tokens_details.as_ref();
    let cached_tokens = details.map_or(0, |details| details.cached_tokens);
    let cache_creation_tokens = details.map_or(0, |details| details.cache_creation_tokens);
    completion_cost_with_cache_details_with_source(
        source,
        model,
        usage.prompt_tokens,
        cached_tokens,
        cache_creation_tokens,
        usage.completion_tokens,
    )
}

/// Compute the cost of a resolved [`ModelPricing`] row, returning `None` when
/// the catalog knows the model but has no meaningful prices for it.
fn cost_from_pricing(
    pricing: &ModelPricing,
    prompt_tokens: u64,
    cached_tokens: u64,
    cache_creation_tokens: u64,
    completion_tokens: u64,
) -> Option<f64> {
    if pricing.price_known == Some(false) {
        return None;
    }
    Some(compute_cost(
        pricing,
        prompt_tokens,
        cached_tokens,
        cache_creation_tokens,
        completion_tokens,
    ))
}
