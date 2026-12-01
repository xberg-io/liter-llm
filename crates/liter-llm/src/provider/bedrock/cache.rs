//! Bedrock Converse prompt-caching support: `cachePoint` placement and usage counts.

use serde_json::Value;

/// Where a Converse request may carry `cachePoint` blocks, resolved from its model.
///
/// AWS models differ in what they accept, and an unsupported `cachePoint` (or a `ttl`
/// on a model that has only the five-minute default) is a `ValidationException`, so
/// each placement is gated separately.
#[derive(Clone, Copy, Default)]
pub(super) struct CachePoints {
    /// The model accepts `cachePoint` in `system` and message content.
    pub(super) enabled: bool,
    /// The model accepts `cachePoint` after a tool definition. Amazon Nova caches
    /// only `system` and `messages`.
    pub(super) tools: bool,
    /// The model accepts the one-hour `ttl`. Amazon Nova supports the default only.
    one_hour_ttl: bool,
}

impl CachePoints {
    /// The placements `model` allows.
    pub(super) fn for_model(model: &str) -> Self {
        // ~keep An inference-profile id prefixes the model id with a region group
        // ~keep (`us.`, `eu.`, `global.`, ...), so match on the segment after it.
        let family = model.rsplit('.').next().unwrap_or(model);
        // ~keep AWS documents explicit prompt caching for these families only; anything
        // ~keep else (Titan, Llama, Mistral, DeepSeek, an unlisted model) rejects the
        // ~keep block. New families are added here when AWS documents them.
        // ~keep https://docs.aws.amazon.com/bedrock/latest/userguide/prompt-caching.html
        const CACHE_POINT_FAMILIES: &[&str] = &[
            "claude-3-5-sonnet-20241022",
            "claude-3-5-haiku",
            "claude-3-7-sonnet",
            "claude-haiku-4",
            "claude-opus-4",
            "claude-sonnet-4",
            "claude-haiku-5",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-fable-5",
            "claude-mythos-5",
            "nova-",
        ];
        let enabled = CACHE_POINT_FAMILIES.iter().any(|prefix| family.starts_with(prefix));
        // ~keep The one-hour lifetime is a separate model capability: Opus 4.1 and
        // ~keep Sonnet 4 accept checkpoints but document five-minute caching only, so
        // ~keep a `ttl` reaches them as a `ValidationException`. The families below are
        // ~keep the ones whose model card lists "5 minutes, 1 hour".
        const ONE_HOUR_TTL_FAMILIES: &[&str] = &[
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-sonnet-4-6",
            "claude-haiku-5-5",
            "claude-sonnet-5",
            "claude-opus-4-5",
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-5",
            "claude-fable-5",
            "claude-mythos-5",
        ];
        let one_hour_ttl = ONE_HOUR_TTL_FAMILIES.iter().any(|prefix| family.starts_with(prefix));
        Self {
            enabled,
            tools: enabled && family.starts_with("claude-"),
            one_hour_ttl,
        }
    }

    /// The `cachePoint` block for an OpenAI `cache_control` marker, when this model
    /// accepts one at that position.
    pub(super) fn block(self, cache_control: &Value) -> Option<Value> {
        if !self.enabled {
            return None;
        }
        let mut point = serde_json::json!({"type": "default"});
        // ~keep Only the one-hour lifetime is sent: it is the only value outside the
        // ~keep default, and AWS rejects `ttl` on models that cannot honour it.
        if self.one_hour_ttl && cache_control.get("ttl").and_then(Value::as_str) == Some("1h") {
            point["ttl"] = serde_json::json!("1h");
        }
        Some(serde_json::json!({"cachePoint": point}))
    }
}

/// Cache read and cache write token counts from a Converse `usage` object.
///
/// Converse reports the two counts directly for a cached call; when only the
/// per-TTL `cacheDetails` breakdown is present, its entries sum to the writes.
pub(super) fn cache_token_counts(usage: Option<&Value>) -> (u64, u64) {
    let Some(usage) = usage else {
        return (0, 0);
    };
    let read = usage.get("cacheReadInputTokens").and_then(Value::as_u64).unwrap_or(0);
    let write = usage
        .get("cacheWriteInputTokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            usage.get("cacheDetails").and_then(Value::as_array).map(|details| {
                details
                    .iter()
                    .filter_map(|d| d.get("inputTokens").and_then(Value::as_u64))
                    .sum()
            })
        })
        .unwrap_or(0);
    (read, write)
}
