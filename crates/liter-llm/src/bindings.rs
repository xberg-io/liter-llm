//! Binding-friendly API surface for FFI/polyglot bindings.
//!
//! This module provides simplified constructors that avoid trait objects and
//! opaque types, making it straightforward for alef-generated bindings to
//! create a [`DefaultClient`] from plain scalar values.

use std::time::Duration;

#[cfg(all(feature = "native-http", feature = "tower"))]
use std::sync::Arc;

use crate::DefaultClient;
#[cfg(all(feature = "native-http", feature = "tower"))]
use crate::client::managed::ManagedClient;
use crate::client::{ClientConfigBuilder, LlmConfig};
use crate::error::{LiterLlmError, Result};

/// Binding-friendly options for constructing a client without an unbounded response body.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ClientOptions {
    /// Provider API key; an empty value omits the authentication header.
    pub api_key: String,
    /// Optional provider base URL override.
    pub base_url: Option<String>,
    /// Optional request timeout in seconds.
    pub timeout_secs: Option<u64>,
    /// Optional connect timeout in seconds. A connect timeout is retried up to `max_retries` times.
    /// Zero is an error on every target. `wasm32` ignores any other value.
    pub connect_timeout_secs: Option<u64>,
    /// Optional retry count for retryable provider failures.
    pub max_retries: Option<u32>,
    /// Optional maximum number of response bytes retained in memory.
    pub max_response_bytes: Option<u64>,
    /// Optional model or provider hint used for initial provider selection.
    pub model_hint: Option<String>,
    /// Optional CIDR networks the client never connects to, such as `"169.254.0.0/16"`.
    /// A host name is refused when any address it resolves to is in a listed network.
    /// A bad entry is a `BadRequest` error that names the value.
    /// `wasm32` refuses a list that is not empty with a `BadRequest` error.
    pub blocked_networks: Option<Vec<String>>,
}

/// Create a client from binding-friendly options.
///
/// # Errors
///
/// Returns [`LiterLlmError::BadRequest`] for a zero or platform-overflowing
/// `max_response_bytes`, a zero `connect_timeout_secs`, a `blocked_networks` entry that is not a CIDR
/// network, plus the errors documented by [`create_client`].
#[cfg(feature = "native-http")]
pub fn create_client_with_options(options: ClientOptions) -> Result<DefaultClient> {
    let mut builder = ClientConfigBuilder::new(options.api_key);
    if let Some(url) = options.base_url {
        builder = builder.base_url(url);
    }
    if let Some(secs) = options.timeout_secs {
        builder = builder.timeout(Duration::from_secs(secs));
    }
    if let Some(secs) = options.connect_timeout_secs {
        builder = builder.connect_timeout(Duration::from_secs(secs));
    }
    if let Some(retries) = options.max_retries {
        builder = builder.max_retries(retries);
    }
    if let Some(limit) = options.max_response_bytes {
        let limit = usize::try_from(limit).map_err(|_| LiterLlmError::BadRequest {
            message: "max_response_bytes exceeds the platform limit".into(),
            status: 400,
            upstream: None,
        })?;
        builder = builder.max_response_bytes(limit)?;
    }
    if let Some(networks) = options.blocked_networks {
        builder = builder.blocked_networks(networks);
    }
    DefaultClient::new(builder.build(), options.model_hint.as_deref())
}

/// Create a new LLM client with simple scalar configuration.
///
/// This is the primary binding entry-point. All parameters except `api_key`
/// are optional — omitting them uses the same defaults as
/// [`ClientConfigBuilder`].
///
/// # Errors
///
/// Returns [`LiterLlmError`] if the underlying HTTP client cannot be
/// constructed, or if the resolved provider configuration is invalid.
pub fn create_client(
    api_key: String,
    base_url: Option<String>,
    timeout_secs: Option<u64>,
    max_retries: Option<u32>,
    model_hint: Option<String>,
) -> Result<DefaultClient> {
    let mut builder = ClientConfigBuilder::new(api_key);

    if let Some(url) = base_url {
        builder = builder.base_url(url);
    }
    if let Some(secs) = timeout_secs {
        builder = builder.timeout(Duration::from_secs(secs));
    }
    if let Some(retries) = max_retries {
        builder = builder.max_retries(retries);
    }

    let config = builder.build();
    DefaultClient::new(config, model_hint.as_deref())
}

/// Create a new LLM client from a JSON string.
///
/// The JSON object is a [`LlmConfig`] (snake_case). It is the crate's only
/// JSON/TOML-facing configuration. Middleware keys (`cache`, `budget`,
/// `cooldown_secs`, `rate_limit`, `in_flight_limit`, `health_check_secs`,
/// `cost_tracking`, `tracing`) are applied: the returned client routes the
/// `LlmClient` methods (`chat`, `chat_stream`, `embed`, `list_models`,
/// `image_generate`, `speech`, `transcribe`, `moderate`, `rerank`, `search`,
/// `ocr`) through the managed Tower stack. File, batch and response operations
/// bypass it. Each `providers` entry becomes this client's own
/// [`ProviderRegistry`](crate::provider::ProviderRegistry), leaving the
/// process-wide registry untouched, so two JSON-created clients cannot clobber
/// each other.
///
/// # Errors
///
/// Returns [`LiterLlmError::BadRequest`] if `json` is not valid JSON, contains
/// unknown fields, or sets middleware keys in a build without the `tower` and
/// `native-http` features. Provider registration failures are propagated.
pub fn create_client_from_json(json: &str) -> Result<DefaultClient> {
    let llm_config: LlmConfig = serde_json::from_str(json).map_err(|error| LiterLlmError::BadRequest {
        message: format!("invalid client config JSON: {error}"),
        status: 400,
        upstream: None,
    })?;

    #[cfg(not(all(feature = "native-http", feature = "tower")))]
    reject_unsupported_middleware(&llm_config)?;

    let model_hint = llm_config.model_hint.clone();
    let config = llm_config.into_client_builder()?.build();
    let client = DefaultClient::new(config.clone(), model_hint.as_deref())?;

    #[cfg(all(feature = "native-http", feature = "tower"))]
    {
        let managed = ManagedClient::from_client(client.clone(), &config)?;
        if managed.has_middleware() {
            return Ok(client.with_managed(Arc::new(managed)));
        }
    }

    Ok(client)
}

/// Fail loudly instead of silently dropping middleware keys this build cannot apply.
#[cfg(not(all(feature = "native-http", feature = "tower")))]
fn reject_unsupported_middleware(llm_config: &LlmConfig) -> Result<()> {
    let set: Vec<&str> = [
        ("cache", llm_config.cache.is_some()),
        ("budget", llm_config.budget.is_some()),
        ("cooldown_secs", llm_config.cooldown_secs.is_some()),
        ("rate_limit", llm_config.rate_limit.is_some()),
        ("in_flight_limit", llm_config.in_flight_limit.is_some()),
        ("health_check_secs", llm_config.health_check_secs.is_some()),
        ("cost_tracking", llm_config.cost_tracking == Some(true)),
        ("tracing", llm_config.tracing == Some(true)),
    ]
    .into_iter()
    .filter_map(|(key, present)| present.then_some(key))
    .collect();

    if set.is_empty() {
        return Ok(());
    }
    Err(LiterLlmError::BadRequest {
        message: format!(
            "client config keys [{}] require the `tower` and `native-http` features, which this build lacks",
            set.join(", ")
        ),
        status: 400,
        upstream: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_client_with_defaults_succeeds() {
        assert!(create_client("sk-test".to_owned(), None, None, None, None).is_ok());
    }

    #[test]
    fn create_client_with_all_options_succeeds() {
        assert!(
            create_client(
                "sk-test".to_owned(),
                Some("https://api.openai.com/v1".to_owned()),
                Some(30),
                Some(5),
                Some("openai/gpt-4o".to_owned()),
            )
            .is_ok()
        );
    }

    #[test]
    fn create_client_from_json_minimal_succeeds() {
        assert!(create_client_from_json(r#"{"api_key": "sk-test"}"#).is_ok());
    }

    #[test]
    fn create_client_from_json_accepts_response_body_limit() {
        assert!(create_client_from_json(r#"{"api_key":"sk-test","max_response_bytes":33554432}"#).is_ok());
    }

    #[test]
    fn create_client_from_json_rejects_zero_response_body_limit() {
        let error = create_client_from_json(r#"{"api_key":"sk-test","max_response_bytes":0}"#)
            .err()
            .expect("zero must be rejected");
        assert!(matches!(error, LiterLlmError::BadRequest { status: 400, .. }));
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn create_client_with_options_accepts_response_body_limit() {
        let client = create_client_with_options(ClientOptions {
            api_key: "sk-test".into(),
            max_response_bytes: Some(32 * 1024 * 1024),
            ..ClientOptions::default()
        });
        assert!(client.is_ok());
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn create_client_with_options_accepts_a_connect_timeout() {
        let options: ClientOptions =
            serde_json::from_str(r#"{"api_key":"sk-test","connect_timeout_secs":3}"#).expect("options parse");
        assert_eq!(options.connect_timeout_secs, Some(3));
        assert!(create_client_with_options(options).is_ok());
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn create_client_with_options_accepts_blocked_networks() {
        let options: ClientOptions =
            serde_json::from_str(r#"{"api_key":"sk-test","blocked_networks":["169.254.0.0/16","64:ff9b::/96"]}"#)
                .expect("options parse");
        assert_eq!(options.blocked_networks.as_ref().map(Vec::len), Some(2));
        assert!(create_client_with_options(options).is_ok());
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn create_client_with_options_rejects_a_bad_blocked_network() {
        let error = create_client_with_options(ClientOptions {
            api_key: "sk-test".into(),
            blocked_networks: Some(vec!["not-a-network".into()]),
            ..ClientOptions::default()
        })
        .err()
        .expect("a bad entry must be refused");
        match error {
            LiterLlmError::BadRequest { message, .. } => {
                assert!(message.contains("not-a-network"), "{message}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[cfg(not(all(feature = "native-http", feature = "tower")))]
    #[test]
    fn create_client_from_json_rejects_middleware_keys_without_tower() {
        let err = create_client_from_json(
            r#"{"api_key": "sk-test", "cache": {"max_entries": 8}, "budget": {"global_limit": 1.0}, "tracing": false}"#,
        )
        .err()
        .expect("middleware keys must not be silently dropped");
        match err {
            LiterLlmError::BadRequest { message, status, .. } => {
                assert_eq!(status, 400);
                assert!(message.contains("cache, budget"), "message = {message}");
                assert!(
                    !message.contains("tracing"),
                    "tracing=false is not a middleware request"
                );
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn create_client_from_json_accepts_bedrock_and_load_env() {
        create_client_from_json(
            r#"{"model":"bedrock/anthropic.claude-3-sonnet-20240229-v1:0","load_env":false,
                "bedrock":{"region":"eu-central-1","cross_region_prefix":"eu"}}"#,
        )
        .expect("bedrock and load_env must be accepted");
    }

    #[test]
    fn create_client_from_json_accepts_blocked_networks() {
        assert!(create_client_from_json(r#"{"api_key":"sk-test","blocked_networks":["169.254.0.0/16"]}"#).is_ok());
    }

    #[test]
    fn create_client_from_json_invalid_json_returns_error() {
        let result = create_client_from_json("not json {{{");
        let err = result.err().expect("invalid JSON should return an error");
        assert!(matches!(err, LiterLlmError::BadRequest { .. }));
    }
}
