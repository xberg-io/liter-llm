//! Canonical, binding-friendly LLM client configuration.
//!
//! [`LlmConfig`] is plain serde data (no secrets, no trait objects, no
//! `Duration`) so it can be constructed directly from JSON/TOML/YAML in any
//! language binding and converted into a [`super::ClientConfigBuilder`] via
//! [`LlmConfig::into_client_builder`]. A configured `providers` list becomes
//! that client's own [`ProviderRegistry`], so loading a configuration never
//! writes the process-wide registry.
//!
//! Every type in this module is `Serialize + Deserialize` and generates binding
//! surface in every target language; it is the only JSON/TOML-facing client
//! configuration in the crate.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::provider::ProviderRegistry;
use crate::provider::custom::{CustomProviderConfig, auth_header_from_name};

/// Canonical configuration for an LLM client.
///
/// All fields except `model` are optional so that partially-specified
/// configs (e.g. from environment-driven defaults) round-trip cleanly.
/// Convert to a runtime client configuration via
/// [`LlmConfig::into_client_builder`].
///
/// `temperature` and `max_tokens` are request-time parameters rather than
/// client-level settings; they are carried on this struct for callers to
/// read when building individual requests, and are intentionally **not**
/// mapped by [`LlmConfig::into_client_builder`].
///
/// Implements `Debug` manually (see below) so `api_key` and header values are
/// redacted rather than printed in full.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct LlmConfig {
    /// Model identifier (e.g. `"gpt-4o"`, `"bedrock/anthropic.claude-3-sonnet-20240229-v1:0"`).
    ///
    /// Defaults to the empty string so a config that only names a client-level
    /// setting (a provider list, a timeout) parses, as the former file config did.
    #[serde(default)]
    pub model: String,
    /// API key for authentication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Override base URL. When set, all requests go here and provider
    /// auto-detection is skipped. The model is sent verbatim, except that a
    /// leading `X/` is stripped when `X` is the provider named by `model_hint`
    /// (`"openai"` strips `openai/gpt-4o-mini` to `gpt-4o-mini`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Provider or model hint used for initial provider selection.
    ///
    /// The hint is a client-construction input, not a request parameter, so
    /// [`LlmConfig::into_client_builder`] does not map it; read it directly when
    /// constructing the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_hint: Option<String>,
    /// Request timeout, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Connect timeout, in seconds. A connect timeout is retried up to `max_retries` times.
    /// Zero is an error on every target. `wasm32` ignores any other value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u64>,
    /// Maximum number of retries on 429 / 5xx responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// Maximum number of response bytes retained in memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<u64>,
    /// CIDR networks the client never connects to, such as `"169.254.0.0/16"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_networks: Option<Vec<String>>,
    /// Sampling temperature for requests built from this config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Maximum number of tokens to generate for requests built from this config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Automatically load the API key from the provider's environment variable
    /// when no explicit key is provided (default: `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_env: Option<bool>,
    /// Extra headers sent on every request.
    ///
    /// `extra_headers` is accepted as an alias for configurations written
    /// against the removed TOML-only file config.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "extra_headers")]
    pub headers: Option<HashMap<String, String>>,
    /// Custom provider configurations, in addition to the built-in providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<LlmProviderConfig>>,
    /// Response cache configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<LlmCacheConfig>,
    /// Budget enforcement configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<LlmBudgetConfig>,
    /// Per-model rate limiting configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<LlmRateLimitConfig>,
    /// Global per-client in-flight provider request limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_limit: Option<LlmInFlightLimitConfig>,
    /// Enable per-request cost tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_tracking: Option<bool>,
    /// Enable OpenTelemetry-compatible tracing spans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracing: Option<bool>,
    /// Cooldown duration after transient errors, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_secs: Option<u64>,
    /// Background health check interval, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check_secs: Option<u64>,
    /// AWS Bedrock configuration (region, credentials, cross-region routing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedrock: Option<BedrockConfig>,
}

/// Response cache configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct LlmCacheConfig {
    /// Maximum number of cached entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_entries: Option<usize>,
    /// Cache entry time-to-live, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    /// Cache backend name (e.g. `"memory"`, or an `opendal` scheme).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Backend-specific configuration key/value pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_config: Option<HashMap<String, String>>,
}

/// Budget enforcement configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct LlmBudgetConfig {
    /// Global spend limit in USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_limit: Option<f64>,
    /// Per-model spend limits in USD, keyed by model name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_limits: Option<HashMap<String, f64>>,
    /// Enforcement mode: `"hard"` (reject over-budget requests) or `"soft"` (log only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforcement: Option<String>,
}

/// Per-model rate limiting configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct LlmRateLimitConfig {
    /// Requests per minute limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u32>,
    /// Tokens per minute limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tpm: Option<u64>,
    /// Rate limit window, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<u64>,
}

/// Global per-client in-flight provider request limit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct LlmInFlightLimitConfig {
    /// Maximum simultaneously outstanding provider requests. `None` means unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_in_flight: Option<usize>,
}

/// A custom provider configuration entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct LlmProviderConfig {
    /// Provider name, used to key model prefix matching.
    pub name: String,
    /// Base URL for the provider's OpenAI-compatible API.
    pub base_url: String,
    /// Header name used to carry the API key (defaults to `Authorization` when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_header: Option<String>,
    /// Model name prefixes routed to this provider (e.g. `["my-provider/"]`).
    #[serde(default)]
    pub model_prefixes: Vec<String>,
}

impl LlmProviderConfig {
    /// This entry as the runtime config that a
    /// [`ProviderRegistry`](crate::provider::ProviderRegistry) registers.
    ///
    /// `auth_header` is matched case-insensitively.
    pub(crate) fn to_custom_provider_config(&self) -> CustomProviderConfig {
        CustomProviderConfig {
            name: self.name.clone(),
            base_url: self.base_url.clone(),
            auth_header: auth_header_from_name(self.auth_header.as_deref()),
            model_prefixes: self.model_prefixes.clone(),
        }
    }
}

/// AWS Bedrock configuration.
///
/// All fields are optional; anything left unset falls back to the standard
/// AWS environment variables (`AWS_DEFAULT_REGION` / `AWS_REGION`,
/// `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`,
/// `BEDROCK_CROSS_REGION`).
///
/// A Bedrock API key in `AWS_BEARER_TOKEN_BEDROCK` authenticates on its own and
/// needs none of the credential fields below. It is read per request rather than
/// from this struct; in a build that can sign (the `bedrock` feature) a credential
/// set here takes precedence over it.
///
/// Implements `Debug` manually (see below) so the AWS credential fields are
/// redacted rather than printed in full.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct BedrockConfig {
    /// AWS region (e.g. `"us-east-1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Cross-region inference profile prefix (e.g. `"us"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_region_prefix: Option<String>,
    /// Explicit AWS access key ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<String>,
    /// Explicit AWS secret access key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_access_key: Option<String>,
    /// Explicit AWS session token (temporary credentials).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
}

/// Manual `Debug` impl: `access_key_id`, `secret_access_key`, and
/// `session_token` are AWS credentials and must never appear in full in logs
/// or error messages produced via `{:?}`.
impl std::fmt::Debug for BedrockConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BedrockConfig")
            .field("region", &self.region)
            .field("cross_region_prefix", &self.cross_region_prefix)
            .field("access_key_id", &self.access_key_id.as_ref().map(|_| "[redacted]"))
            .field(
                "secret_access_key",
                &self.secret_access_key.as_ref().map(|_| "[redacted]"),
            )
            .field("session_token", &self.session_token.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

/// Manual `Debug` impl: `api_key` must never appear in full via `{:?}`.
/// Header values are also redacted, since custom auth headers (e.g. a
/// bearer token in a non-standard header) can carry secrets too; header
/// *names* are kept so the shape of the config is still inspectable.
impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_headers: Option<Vec<(&str, &str)>> = self.headers.as_ref().map(|headers| {
            let mut kvs: Vec<(&str, &str)> = headers.keys().map(|k| (k.as_str(), "[redacted]")).collect();
            kvs.sort_unstable_by_key(|(k, _)| *k);
            kvs
        });

        f.debug_struct("LlmConfig")
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("base_url", &self.base_url)
            .field("model_hint", &self.model_hint)
            .field("timeout_secs", &self.timeout_secs)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("max_retries", &self.max_retries)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("blocked_networks", &self.blocked_networks)
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("load_env", &self.load_env)
            .field("headers", &redacted_headers)
            .field("providers", &self.providers)
            .field("cache", &self.cache)
            .field("budget", &self.budget)
            .field("rate_limit", &self.rate_limit)
            .field("in_flight_limit", &self.in_flight_limit)
            .field("cost_tracking", &self.cost_tracking)
            .field("tracing", &self.tracing)
            .field("cooldown_secs", &self.cooldown_secs)
            .field("health_check_secs", &self.health_check_secs)
            .field("bedrock", &self.bedrock)
            .finish()
    }
}

impl LlmConfig {
    /// Convert into a [`super::ClientConfigBuilder`], applying every field
    /// that is set.
    ///
    /// `model`, `temperature`, `max_tokens` and `model_hint` are request- or
    /// client-construction parameters and are not mapped onto the builder; read
    /// them directly from this struct.
    ///
    /// A non-empty `providers` list becomes this client's own
    /// [`ProviderRegistry`], consulted before the process-wide registry that
    /// [`register_custom_provider`](crate::register_custom_provider) writes.
    /// Loading a configuration therefore says nothing about any other client
    /// and never mutates the process-wide registry; call
    /// [`register_custom_provider`](crate::register_custom_provider) itself to
    /// share a provider with every client.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::BadRequest`](crate::error::LiterLlmError::BadRequest)
    /// when a configured provider has an empty name, base URL or model prefix, an
    /// API-key header name that is not a valid HTTP header, or a base URL the
    /// outbound policy refuses.
    #[tracing::instrument(level = "debug", skip(self), fields(model = %self.model))]
    pub fn into_client_builder(self) -> Result<super::ClientConfigBuilder> {
        let api_key = self.api_key.unwrap_or_default();
        let mut builder = super::ClientConfigBuilder::new(api_key);

        if let Some(enabled) = self.load_env {
            builder = builder.load_env(enabled);
        }
        if let Some(url) = self.base_url {
            builder = builder.base_url(url);
        }
        if let Some(t) = self.timeout_secs {
            builder = builder.timeout(Duration::from_secs(t));
        }
        if let Some(t) = self.connect_timeout_secs {
            builder = builder.connect_timeout(Duration::from_secs(t));
        }
        if let Some(r) = self.max_retries {
            builder = builder.max_retries(r);
        }
        if let Some(limit) = self.max_response_bytes {
            let limit = usize::try_from(limit).map_err(|_| crate::error::LiterLlmError::BadRequest {
                message: "max_response_bytes exceeds the platform limit".into(),
                status: 400,
                upstream: None,
            })?;
            if limit == 0 {
                return Err(crate::error::LiterLlmError::BadRequest {
                    message: "max_response_bytes must be nonzero".into(),
                    status: 400,
                    upstream: None,
                });
            }
            builder.config.max_response_bytes = Some(limit);
        }
        if let Some(networks) = self.blocked_networks {
            builder = builder.blocked_networks(networks);
        }

        #[cfg(any(feature = "native-http", feature = "wasm-http"))]
        if let Some(headers) = self.headers {
            for (k, v) in headers {
                if reqwest::header::HeaderName::from_bytes(k.as_bytes()).is_ok()
                    && reqwest::header::HeaderValue::from_str(&v).is_ok()
                {
                    builder.config.extra_headers.push((k, v));
                }
            }
        }

        #[cfg(feature = "tower")]
        {
            if let Some(cache) = self.cache {
                use crate::tower::{CacheBackend, CacheConfig};
                let backend = match cache.backend.as_deref() {
                    Some("memory") | None => CacheBackend::Memory,
                    #[cfg(feature = "opendal-cache")]
                    // ~keep "memory" means the in-process LRU, so OpenDAL's own memory service
                    // ~keep is reachable explicitly as "opendal:<scheme>".
                    Some(scheme) => CacheBackend::OpenDal {
                        scheme: scheme.strip_prefix("opendal:").unwrap_or(scheme).to_string(),
                        config: cache.backend_config.unwrap_or_default(),
                    },
                    #[cfg(not(feature = "opendal-cache"))]
                    Some(_) => CacheBackend::Memory,
                };
                builder = builder.cache(CacheConfig {
                    max_entries: cache.max_entries.unwrap_or(256),
                    ttl: Duration::from_secs(cache.ttl_seconds.unwrap_or(300)),
                    backend,
                });
            }

            if let Some(budget) = self.budget {
                use crate::tower::{BudgetConfig, Enforcement};
                builder = builder.budget(BudgetConfig {
                    global_limit: budget.global_limit,
                    model_limits: budget.model_limits.unwrap_or_default(),
                    enforcement: match budget.enforcement.as_deref() {
                        Some("soft") => Enforcement::Soft,
                        _ => Enforcement::Hard,
                    },
                });
            }

            if let Some(secs) = self.cooldown_secs {
                builder = builder.cooldown(Duration::from_secs(secs));
            }

            if let Some(rl) = self.rate_limit {
                use crate::tower::RateLimitConfig;
                builder = builder.rate_limit(RateLimitConfig {
                    rpm: rl.rpm,
                    tpm: rl.tpm,
                    window: Duration::from_secs(rl.window_seconds.unwrap_or(60)),
                });
            }

            if let Some(limit) = self.in_flight_limit {
                use crate::tower::InFlightLimitConfig;
                builder = builder.in_flight_limit(InFlightLimitConfig {
                    max_in_flight: limit.max_in_flight,
                });
            }

            if let Some(secs) = self.health_check_secs {
                builder = builder.health_check(Duration::from_secs(secs));
            }

            if let Some(ct) = self.cost_tracking {
                builder = builder.cost_tracking(ct);
            }

            if let Some(t) = self.tracing {
                builder = builder.tracing(t);
            }
        }

        if let Some(bedrock) = self.bedrock {
            if let Some(region) = bedrock.region {
                builder = builder.bedrock_region(region);
            }
            if let Some(prefix) = bedrock.cross_region_prefix {
                builder = builder.bedrock_cross_region_prefix(prefix);
            }
            if bedrock.access_key_id.is_some() || bedrock.secret_access_key.is_some() {
                builder = builder.bedrock_credentials(
                    bedrock.access_key_id.unwrap_or_default(),
                    bedrock.secret_access_key.unwrap_or_default(),
                    bedrock.session_token,
                );
            }
        }

        if let Some(providers) = self.providers
            && !providers.is_empty()
        {
            let registry = ProviderRegistry::new();
            for provider in &providers {
                registry.register(provider.to_custom_provider_config())?;
            }
            builder = builder.provider_registry(Arc::new(registry));
        }

        Ok(builder)
    }

    /// Get the custom provider configurations from this config.
    pub fn providers(&self) -> &[LlmProviderConfig] {
        self.providers.as_deref().unwrap_or(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal() -> LlmConfig {
        LlmConfig {
            model: "gpt-4o".to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn default_has_empty_model_and_no_optionals() {
        let config = LlmConfig::default();
        assert_eq!(config.model, "");
        assert!(config.api_key.is_none());
        assert!(config.base_url.is_none());
        assert!(config.bedrock.is_none());
        assert!(config.providers.is_none());
    }

    #[test]
    fn empty_optionals_are_omitted_from_json() {
        let config = minimal();
        let json = serde_json::to_string(&config).expect("serialize should succeed");
        assert_eq!(json, r#"{"model":"gpt-4o"}"#);
    }

    #[test]
    fn empty_optionals_are_omitted_from_toml() {
        let config = minimal();
        let toml = toml::to_string(&config).expect("serialize should succeed");
        assert_eq!(toml.trim(), r#"model = "gpt-4o""#);
    }

    #[test]
    fn json_round_trip_with_parity_fields() {
        let mut headers = HashMap::new();
        headers.insert("X-Custom".to_owned(), "value".to_owned());

        let config = LlmConfig {
            model: "gpt-4o".to_owned(),
            api_key: Some("sk-test".to_owned()),
            base_url: Some("https://api.example.com/v1".to_owned()),
            timeout_secs: Some(120),
            max_retries: Some(5),
            temperature: Some(0.7),
            max_tokens: Some(4096),
            load_env: Some(false),
            headers: Some(headers),
            ..Default::default()
        };

        let json = serde_json::to_string(&config).expect("serialize should succeed");
        let round_tripped: LlmConfig = serde_json::from_str(&json).expect("deserialize should succeed");
        assert_eq!(round_tripped, config);
    }

    #[test]
    fn toml_round_trip_with_bedrock_and_custom_provider() {
        let toml = r#"
model = "bedrock/anthropic.claude-3-sonnet-20240229-v1:0"
api_key = "unused-for-sigv4"

[bedrock]
region = "eu-central-1"
cross_region_prefix = "eu"

[[providers]]
name = "my-provider"
base_url = "https://my-llm.example.com/v1"
model_prefixes = ["my-provider/"]
"#;
        let config: LlmConfig = toml::from_str(toml).expect("TOML should parse");
        assert_eq!(config.model, "bedrock/anthropic.claude-3-sonnet-20240229-v1:0");
        assert_eq!(
            config.bedrock.as_ref().and_then(|b| b.region.as_deref()),
            Some("eu-central-1")
        );
        assert_eq!(
            config.bedrock.as_ref().and_then(|b| b.cross_region_prefix.as_deref()),
            Some("eu")
        );
        assert_eq!(config.providers().len(), 1);
        assert_eq!(config.providers()[0].name, "my-provider");

        let serialized = toml::to_string(&config).expect("serialize should succeed");
        let round_tripped: LlmConfig = toml::from_str(&serialized).expect("re-parse should succeed");
        assert_eq!(round_tripped, config);
    }

    #[test]
    fn into_client_builder_maps_core_fields() {
        let config = LlmConfig {
            model: "gpt-4o".to_owned(),
            api_key: Some("sk-test".to_owned()),
            timeout_secs: Some(30),
            connect_timeout_secs: Some(3),
            max_retries: Some(2),
            ..Default::default()
        };
        let client_config = config.into_client_builder().expect("the config maps").build();
        assert_eq!(client_config.timeout, Duration::from_secs(30));
        assert_eq!(client_config.connect_timeout, Duration::from_secs(3));
        assert_eq!(client_config.max_retries, 2);
    }

    #[test]
    fn into_client_builder_maps_bedrock_region() {
        let config = LlmConfig {
            model: "bedrock/anthropic.claude-3-sonnet-20240229-v1:0".to_owned(),
            bedrock: Some(BedrockConfig {
                region: Some("eu-central-1".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let client_config = config.into_client_builder().expect("the config maps").build();
        assert_eq!(client_config.bedrock_region.as_deref(), Some("eu-central-1"));
    }

    #[test]
    fn into_client_builder_maps_bedrock_credentials() {
        let config = LlmConfig {
            model: "bedrock/anthropic.claude-3-sonnet-20240229-v1:0".to_owned(),
            bedrock: Some(BedrockConfig {
                access_key_id: Some("AKIAEXAMPLE".to_owned()),
                secret_access_key: Some("secret".to_owned()),
                session_token: Some("token".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let client_config = config.into_client_builder().expect("the config maps").build();
        assert_eq!(client_config.bedrock_access_key_id.as_deref(), Some("AKIAEXAMPLE"));
        assert_eq!(client_config.bedrock_secret_access_key.as_deref(), Some("secret"));
        assert_eq!(client_config.bedrock_session_token.as_deref(), Some("token"));
    }

    fn config_with_provider(base_url: &str) -> LlmConfig {
        LlmConfig {
            model: "my-provider/some-model".to_owned(),
            api_key: Some("sk-test".to_owned()),
            providers: Some(vec![LlmProviderConfig {
                name: "my-provider".to_owned(),
                base_url: base_url.to_owned(),
                auth_header: None,
                model_prefixes: vec!["my-provider/".to_owned()],
            }]),
            ..Default::default()
        }
    }

    /// Revert line: drop the `providers` block from `into_client_builder` and the model falls back
    /// to the built-in OpenAI provider instead of the configured host.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    #[test]
    #[serial_test::serial(outbound_policy)]
    fn a_configured_provider_routes_its_prefix_without_touching_the_global_registry() {
        let client = crate::DefaultClient::new(
            config_with_provider("https://a.example.com/v1")
                .into_client_builder()
                .expect("the config maps")
                .build(),
            None,
        )
        .expect("client construction should succeed");

        let routed = client
            .resolve_provider_for_model("my-provider/some-model")
            .expect("the configured provider claims the prefix it names");
        assert_eq!(routed.name(), "my-provider");
        assert_eq!(routed.base_url(), "https://a.example.com/v1");
        assert!(
            crate::provider::custom::detect_custom_provider("my-provider/some-model").is_none(),
            "applying a config must not write the process-wide registry"
        );
    }

    /// Revert line: register config providers globally in `into_client_builder`, and the second
    /// config's host replaces the first one's for both clients.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    #[test]
    #[serial_test::serial(outbound_policy)]
    fn two_configs_with_the_same_provider_name_keep_their_own_hosts() {
        let clients: Vec<crate::DefaultClient> = ["https://first.example/v1", "https://second.example/v1"]
            .into_iter()
            .map(|base_url| {
                crate::DefaultClient::new(
                    config_with_provider(base_url)
                        .into_client_builder()
                        .expect("the config maps")
                        .build(),
                    None,
                )
                .expect("client construction should succeed")
            })
            .collect();

        for (client, expected) in clients
            .iter()
            .zip(["https://first.example/v1", "https://second.example/v1"])
        {
            let routed = client
                .resolve_provider_for_model("my-provider/some-model")
                .expect("each client routes its own provider");
            assert_eq!(routed.base_url(), expected);
        }
    }

    /// Revert line: drop the `providers` block from `into_client_builder` and the hinted client
    /// resolves to the built-in OpenAI provider.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    #[test]
    #[serial_test::serial(outbound_policy)]
    fn a_model_hint_names_a_configured_provider() {
        let client = crate::DefaultClient::new(
            config_with_provider("https://a.example.com/v1")
                .into_client_builder()
                .expect("the config maps")
                .build(),
            Some("my-provider/some-model"),
        )
        .expect("the hint names the configured provider");

        let routed = client
            .resolve_provider_for_model("my-provider/some-model")
            .expect("the hinted provider serves the model");
        assert_eq!(routed.name(), "my-provider");
        assert_eq!(routed.base_url(), "https://a.example.com/v1");

        let bare = client
            .resolve_provider_for_model("some-model")
            .expect("the hint pins a bare model to the configured provider");
        assert_eq!(bare.base_url(), "https://a.example.com/v1");
    }

    #[test]
    fn an_invalid_configured_provider_is_refused() {
        let mut config = config_with_provider("https://a.example.com/v1");
        config.providers = Some(vec![LlmProviderConfig {
            name: "my-provider".to_owned(),
            base_url: "https://a.example.com/v1".to_owned(),
            auth_header: None,
            model_prefixes: Vec::new(),
        }]);

        let error = config
            .into_client_builder()
            .err()
            .expect("a provider with no model prefix must be refused");
        assert!(matches!(
            error,
            crate::error::LiterLlmError::BadRequest { status: 400, .. }
        ));
    }

    /// Revert line: consult only a client registry and drop the process-wide fallback, and a
    /// client built from a config without `providers` no longer sees a global registration.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    #[test]
    #[serial_test::serial(outbound_policy)]
    fn a_global_registration_still_answers_a_client_built_from_a_config() {
        let provider =
            CustomProviderConfig::new("my-provider", "https://global.example/v1").with_model_prefix("my-provider/");
        crate::register_custom_provider(provider).expect("global registration should succeed");

        let client = crate::DefaultClient::new(
            LlmConfig {
                api_key: Some("sk-test".to_owned()),
                ..minimal()
            }
            .into_client_builder()
            .expect("the config maps")
            .build(),
            None,
        )
        .expect("client construction should succeed");
        let routed = client
            .resolve_provider_for_model("my-provider/some-model")
            .expect("the process-wide registry still answers");
        assert_eq!(routed.base_url(), "https://global.example/v1");

        crate::unregister_custom_provider("my-provider").expect("cleanup should succeed");
    }

    #[test]
    fn debug_format_redacts_llm_config_api_key_and_header_values() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_owned(), "Bearer super-secret-token".to_owned());

        let config = LlmConfig {
            model: "gpt-4o".to_owned(),
            api_key: Some("sk-live-do-not-leak-me".to_owned()),
            headers: Some(headers),
            ..Default::default()
        };

        let debug_output = format!("{config:?}");
        assert!(
            !debug_output.contains("sk-live-do-not-leak-me"),
            "api_key must not appear in Debug output: {debug_output}"
        );
        assert!(
            !debug_output.contains("super-secret-token"),
            "header value must not appear in Debug output: {debug_output}"
        );
        assert!(
            debug_output.contains("Authorization"),
            "header name should still be visible for inspectability: {debug_output}"
        );
        assert!(
            debug_output.contains("gpt-4o"),
            "non-secret fields should still be visible: {debug_output}"
        );
    }

    #[test]
    fn debug_format_redacts_bedrock_config_credentials() {
        let bedrock = BedrockConfig {
            region: Some("us-east-1".to_owned()),
            access_key_id: Some("AKIALEAKEDVALUE".to_owned()),
            secret_access_key: Some("do-not-leak-secret".to_owned()),
            session_token: Some("do-not-leak-token".to_owned()),
            ..Default::default()
        };

        let debug_output = format!("{bedrock:?}");
        assert!(
            !debug_output.contains("AKIALEAKEDVALUE"),
            "access_key_id must not appear in Debug output: {debug_output}"
        );
        assert!(
            !debug_output.contains("do-not-leak-secret"),
            "secret_access_key must not appear in Debug output: {debug_output}"
        );
        assert!(
            !debug_output.contains("do-not-leak-token"),
            "session_token must not appear in Debug output: {debug_output}"
        );
        assert!(
            debug_output.contains("us-east-1"),
            "non-secret fields should still be visible: {debug_output}"
        );
    }

    #[cfg(feature = "native-http")]
    #[test]
    #[serial_test::serial(outbound_policy)]
    fn create_client_from_json_keeps_each_provider_on_its_own_client() {
        let json = |base_url: &str| {
            format!(
                r#"{{"model":"my-provider/some-model","api_key":"sk-test","providers":[{{"name":"my-provider","base_url":"{base_url}","model_prefixes":["my-provider/"]}}]}}"#
            )
        };
        let first = crate::create_client_from_json(&json("https://first.example/v1")).expect("first client");
        let second = crate::create_client_from_json(&json("https://second.example/v1")).expect("second client");

        assert_eq!(
            first
                .resolve_provider_for_model("my-provider/some-model")
                .expect("first client routes its provider")
                .base_url(),
            "https://first.example/v1"
        );
        assert_eq!(
            second
                .resolve_provider_for_model("my-provider/some-model")
                .expect("second client routes its provider")
                .base_url(),
            "https://second.example/v1"
        );
        assert!(
            crate::provider::custom::detect_custom_provider("my-provider/some-model").is_none(),
            "a JSON config must not write the process-wide registry"
        );
    }

    #[test]
    fn into_client_builder_maps_response_body_limit_and_blocked_networks() {
        let config = LlmConfig {
            model: "gpt-4o".to_owned(),
            max_response_bytes: Some(1024),
            blocked_networks: Some(vec!["169.254.0.0/16".to_owned()]),
            ..Default::default()
        };
        let client_config = config.into_client_builder().expect("the config maps").build();
        assert_eq!(client_config.max_response_bytes, Some(1024));
        assert_eq!(
            client_config.blocked_networks.as_deref(),
            Some(&["169.254.0.0/16".to_owned()][..])
        );
    }

    #[test]
    fn a_zero_response_body_limit_is_refused() {
        let config = LlmConfig {
            model: "gpt-4o".to_owned(),
            max_response_bytes: Some(0),
            ..Default::default()
        };
        assert!(config.into_client_builder().is_err(), "zero must be refused");
    }

    #[test]
    fn extra_headers_is_accepted_as_the_former_file_config_key() {
        let config: LlmConfig = serde_json::from_str(r#"{"model":"gpt-4o","extra_headers":{"X-Custom":"value"}}"#)
            .expect("the alias parses");
        assert_eq!(
            config
                .headers
                .as_ref()
                .and_then(|h| h.get("X-Custom"))
                .map(String::as_str),
            Some("value")
        );
    }

    #[cfg(feature = "opendal-cache")]
    #[test]
    fn opendal_prefix_selects_opendal_even_for_memory() {
        use crate::tower::CacheBackend;
        let config = |backend: &str| {
            LlmConfig {
                model: "gpt-4o".to_owned(),
                cache: Some(LlmCacheConfig {
                    backend: Some(backend.to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            }
            .into_client_builder()
            .expect("the config maps")
            .build()
            .cache_config
            .expect("cache configured")
            .backend
        };
        assert!(matches!(config("memory"), CacheBackend::Memory));
        match config("opendal:memory") {
            CacheBackend::OpenDal { scheme, .. } => assert_eq!(scheme, "memory"),
            other => panic!("expected OpenDal, got {other:?}"),
        }
        match config("redis") {
            CacheBackend::OpenDal { scheme, .. } => assert_eq!(scheme, "redis"),
            other => panic!("expected OpenDal, got {other:?}"),
        }
    }

    #[test]
    fn debug_format_redacts_bedrock_credentials_nested_under_llm_config() {
        let config = LlmConfig {
            model: "bedrock/anthropic.claude-3-sonnet-20240229-v1:0".to_owned(),
            bedrock: Some(BedrockConfig {
                secret_access_key: Some("nested-leak-check".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let debug_output = format!("{config:?}");
        assert!(
            !debug_output.contains("nested-leak-check"),
            "bedrock secret nested inside LlmConfig must not leak: {debug_output}"
        );
    }
}
