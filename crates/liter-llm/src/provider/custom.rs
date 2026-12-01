//! Runtime registration of custom LLM providers.
//!
//! Allows users to register providers that are not part of the built-in
//! `providers.json` registry.  Custom providers are checked **first** during
//! model detection, so they can override built-in routing.
//!
//! [`register_custom_provider`] writes the process-wide registry. A client that needs its own
//! set of providers holds a [`ProviderRegistry`] instead, and detects through it first.

use std::borrow::Cow;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use super::{Provider, ProviderRegistry};
use crate::error::{LiterLlmError, Result};

/// Thread-safe registry of runtime-registered custom providers.
///
/// Uses `RwLock` so that reads (the hot path inside `detect_provider`) only
/// take a shared lock, while mutations (`register` / `unregister`) take an
/// exclusive lock.
static CUSTOM_PROVIDERS: RwLock<Vec<CustomProviderConfig>> = RwLock::new(Vec::new());

/// Configuration for registering a custom LLM provider at runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomProviderConfig {
    /// Unique name for this provider (e.g., "my-provider").
    pub name: String,
    /// Base URL for the provider's API (e.g., `<https://api.my-provider.com/v1>`).
    pub base_url: String,
    /// Authentication header format.
    pub auth_header: AuthHeaderFormat,
    /// Model name prefixes that route to this provider (e.g., `["my-"]`).
    pub model_prefixes: Vec<String>,
}

/// How the API key is sent in the HTTP request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum AuthHeaderFormat {
    /// Bearer token: `Authorization: Bearer <key>`
    #[default]
    Bearer,
    /// Custom header: e.g., `X-Api-Key: <key>`
    ApiKey(String),
    /// No authentication required.
    None,
}

/// The auth format a configuration's `auth_header` value names.
///
/// Unset, `"Bearer"` and `"Authorization"` send `Authorization: Bearer <key>`, `"none"` sends no
/// auth header, and any other value names a custom header that carries the raw key.
pub(crate) fn auth_header_from_name(name: Option<&str>) -> AuthHeaderFormat {
    match name {
        None => AuthHeaderFormat::Bearer,
        Some(name) if name.eq_ignore_ascii_case("bearer") || name.eq_ignore_ascii_case("authorization") => {
            AuthHeaderFormat::Bearer
        }
        Some(name) if name.eq_ignore_ascii_case("none") => AuthHeaderFormat::None,
        Some(name) => AuthHeaderFormat::ApiKey(name.to_owned()),
    }
}

impl CustomProviderConfig {
    /// A provider with `name` and `base_url`, bearer auth and no model prefixes.
    ///
    /// A provider claims no model until [`with_model_prefix`](Self::with_model_prefix) adds one,
    /// so route nothing to it before then.
    pub fn new(name: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: Vec::new(),
        }
    }

    /// Add a model prefix that routes to this provider, such as `"my-"` or `"my-provider/"`.
    ///
    /// Rust-only: a language binding sets `model_prefixes` on the config itself.
    #[must_use]
    #[cfg_attr(alef, alef(skip))]
    pub fn with_model_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.model_prefixes.push(prefix.into());
        self
    }

    /// Set how the API key is sent.
    ///
    /// Rust-only: a language binding sets `auth_header` on the config itself.
    #[must_use]
    #[cfg_attr(alef, alef(skip))]
    pub fn with_auth_header(mut self, auth_header: AuthHeaderFormat) -> Self {
        self.auth_header = auth_header;
        self
    }

    /// This config as the internal provider the client serves requests through.
    pub(crate) fn as_provider(&self) -> Box<dyn Provider> {
        Box::new(CustomProvider { config: self.clone() })
    }
}

/// Register a custom provider in the global runtime registry.
///
/// The provider will be checked **before** all built-in providers during model
/// detection. If a provider with the same `name` already exists it is replaced.
///
/// # Errors
///
/// Returns an error if the config is invalid (empty name, empty base_url, no
/// model prefixes, or an invalid API-key header name).
#[tracing::instrument(level = "info", skip(config), fields(name = %config.name, base_url = %config.base_url))]
pub fn register_custom_provider(config: CustomProviderConfig) -> Result<()> {
    validate_config(&config)?;
    // ~keep Sync outbound validation catches literal private IPs; GuardedResolver handles DNS SSRF.
    crate::provider::validate_outbound_url_sync(&config.base_url)?;

    let mut providers = CUSTOM_PROVIDERS.write().map_err(|e| LiterLlmError::ServerError {
        message: format!("custom provider registry lock poisoned: {e}"),
        status: 500,
        upstream: None,
    })?;

    if let Some(existing) = providers.iter_mut().find(|p| p.name == config.name) {
        *existing = config;
    } else {
        providers.push(config);
    }

    Ok(())
}

/// Remove a previously registered custom provider by name.
///
/// Returns `true` if a provider with the given name was found and removed,
/// `false` if no such provider existed.
///
/// # Errors
///
/// Returns an error if the custom-provider registry cannot be updated.
#[tracing::instrument(level = "info", skip_all, fields(name = %name))]
pub fn unregister_custom_provider(name: &str) -> Result<bool> {
    let mut providers = CUSTOM_PROVIDERS.write().map_err(|e| LiterLlmError::ServerError {
        message: format!("custom provider registry lock poisoned: {e}"),
        status: 500,
        upstream: None,
    })?;

    let before = providers.len();
    providers.retain(|p| p.name != name);
    Ok(providers.len() < before)
}

/// Try to match a model name against the custom-provider registry.
///
/// Returns a boxed [`Provider`] if a custom provider claims the model,
/// `None` otherwise.  This is called at the **top** of `detect_provider`
/// so custom providers always take priority over built-in ones.
pub(crate) fn detect_custom_provider(model: &str) -> Option<Box<dyn Provider>> {
    let providers = registry();

    for cfg in providers.iter() {
        if cfg.claims_model(model) {
            return Some(cfg.as_provider());
        }
    }

    None
}

/// Try `registry` first, then the process-wide registry, for a provider that claims `model`.
///
/// This is one lookup path for both kinds of entry: a [`CustomProviderConfig`] claims the model
/// prefixes it names, and a [`ProviderAdapter`](super::ProviderAdapter) claims its own `name/`
/// prefix.
pub(crate) fn detect_custom_provider_with(
    registry: Option<&ProviderRegistry>,
    model: &str,
) -> Option<Box<dyn Provider>> {
    registry
        .and_then(|registry| registry.detect(model))
        .or_else(|| detect_custom_provider(model))
}

/// Whether `prefix`, the first `/`-separated segment of `model`, names a registered custom
/// provider: the provider's own name, or a model prefix of its that claims `model`.
pub(crate) fn is_custom_provider_prefix(prefix: &str, model: &str) -> bool {
    registry()
        .iter()
        .any(|cfg| cfg.name == prefix || cfg.claims_model(model))
}

/// The registered custom providers, for reading.
pub(crate) fn registry() -> std::sync::RwLockReadGuard<'static, Vec<CustomProviderConfig>> {
    // ~keep A poisoned lock must not permanently disable custom-provider routing:
    // recover the guard instead of treating every future call as "no custom providers".
    CUSTOM_PROVIDERS.read().unwrap_or_else(|poisoned| {
        tracing::warn!("custom provider registry lock poisoned; recovering");
        poisoned.into_inner()
    })
}

impl CustomProviderConfig {
    /// Whether one of this provider's model prefixes starts `model`.
    pub(crate) fn claims_model(&self, model: &str) -> bool {
        self.model_prefixes
            .iter()
            .any(|prefix| model.starts_with(prefix.as_str()))
    }
}

/// Clear all custom providers.  Intended for test isolation only.
#[cfg(test)]
pub(crate) fn clear_custom_providers() {
    if let Ok(mut providers) = CUSTOM_PROVIDERS.write() {
        providers.clear();
    }
}

pub(crate) fn validate_config(config: &CustomProviderConfig) -> Result<()> {
    if config.name.trim().is_empty() {
        return Err(LiterLlmError::BadRequest {
            message: "custom provider name must not be empty or whitespace-only".into(),
            status: 400,
            upstream: None,
        });
    }
    if config.base_url.trim().is_empty() {
        return Err(LiterLlmError::BadRequest {
            message: "custom provider base_url must not be empty or whitespace-only".into(),
            status: 400,
            upstream: None,
        });
    }
    if config.model_prefixes.is_empty() {
        return Err(LiterLlmError::BadRequest {
            message: "custom provider must have at least one model prefix".into(),
            status: 400,
            upstream: None,
        });
    }
    for prefix in &config.model_prefixes {
        if prefix.is_empty() {
            return Err(LiterLlmError::BadRequest {
                message: "custom provider model prefix must not be empty (would match all models)".into(),
                status: 400,
                upstream: None,
            });
        }
    }
    if let AuthHeaderFormat::ApiKey(header_name) = &config.auth_header
        && http::header::HeaderName::from_bytes(header_name.as_bytes()).is_err()
    {
        return Err(LiterLlmError::BadRequest {
            message: "custom provider API-key header name must be a valid HTTP header name".into(),
            status: 400,
            upstream: None,
        });
    }
    Ok(())
}

/// A runtime-registered custom provider.
///
/// Wraps a [`CustomProviderConfig`] and implements the [`Provider`] trait so
/// the client can use it exactly like a built-in provider.
struct CustomProvider {
    config: CustomProviderConfig,
}

impl Provider for CustomProvider {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn base_url(&self) -> &str {
        &self.config.base_url
    }

    fn auth_header<'a>(&'a self, api_key: &'a str) -> Option<(Cow<'static, str>, Cow<'a, str>)> {
        match &self.config.auth_header {
            AuthHeaderFormat::Bearer => Some((Cow::Borrowed("Authorization"), Cow::Owned(format!("Bearer {api_key}")))),
            AuthHeaderFormat::ApiKey(header_name) => Some((Cow::Owned(header_name.clone()), Cow::Borrowed(api_key))),
            AuthHeaderFormat::None => None,
        }
    }

    fn matches_model(&self, model: &str) -> bool {
        self.config
            .model_prefixes
            .iter()
            .any(|prefix| model.starts_with(prefix.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use serial_test::serial;

    /// Mutex to serialize tests that share the global custom-provider registry.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Acquire the test lock and clear the registry.
    fn setup() -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_custom_providers();
        guard
    }

    #[test]
    #[serial(outbound_policy)]
    fn register_and_detect_by_model_prefix() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: "my-provider".into(),
            base_url: "https://api.my-provider.com/v1".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["my-".into(), "my-provider/".into()],
        };

        register_custom_provider(config).expect("registration should succeed");

        let provider = detect_custom_provider("my-model-7b");
        assert!(provider.is_some(), "should detect custom provider by prefix 'my-'");
        let provider = provider.expect("custom provider should be found");
        assert_eq!(provider.name(), "my-provider");
        assert_eq!(provider.base_url(), "https://api.my-provider.com/v1");

        let provider2 = detect_custom_provider("my-provider/llama-70b");
        assert!(provider2.is_some(), "should detect custom provider by slash prefix");

        let none = detect_custom_provider("gpt-4");
        assert!(none.is_none(), "should not match unrelated model");
    }

    #[test]
    #[serial(outbound_policy)]
    fn a_registered_custom_provider_makes_its_name_a_provider_prefix() {
        let _guard = setup();
        assert!(!is_custom_provider_prefix("acme", "acme/m"), "nothing registered");

        register_custom_provider(CustomProviderConfig {
            name: "acme".into(),
            base_url: "https://api.acme.example/v1".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["acme-".into()],
        })
        .expect("registration should succeed");
        assert!(is_custom_provider_prefix("acme", "acme/m"), "by name");
        assert!(
            !is_custom_provider_prefix("acmeco", "acmeco/m"),
            "the name is the whole segment"
        );
        assert!(
            is_custom_provider_prefix("acme-7b", "acme-7b/m"),
            "a claimed model prefix also counts"
        );

        register_custom_provider(CustomProviderConfig {
            name: "gateway".into(),
            base_url: "https://api.gateway.example/v1".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["beta/".into()],
        })
        .expect("registration should succeed");
        assert!(is_custom_provider_prefix("beta", "beta/m"), "by a claimed model prefix");
        assert!(
            !is_custom_provider_prefix("gamma", "gamma/m"),
            "no provider names gamma"
        );

        assert!(unregister_custom_provider("acme").expect("unregister should succeed"));
        assert!(!is_custom_provider_prefix("acme", "acme/m"), "gone after unregister");
    }

    #[test]
    #[serial(outbound_policy)]
    fn unregister_removes_provider() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: "ephemeral".into(),
            base_url: "https://api.ephemeral.com/v1".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["eph-".into()],
        };

        register_custom_provider(config).expect("registration should succeed");
        assert!(detect_custom_provider("eph-model").is_some());

        let removed = unregister_custom_provider("ephemeral").expect("unregister should succeed");
        assert!(removed, "should return true when provider was found");

        assert!(
            detect_custom_provider("eph-model").is_none(),
            "should no longer detect after unregister"
        );

        let removed_again = unregister_custom_provider("ephemeral").expect("unregister should succeed");
        assert!(!removed_again, "should return false when provider not found");
    }

    #[test]
    #[serial(outbound_policy)]
    fn custom_provider_with_api_key_auth() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: "secure-provider".into(),
            base_url: "https://api.secure.com/v1".into(),
            auth_header: AuthHeaderFormat::ApiKey("X-Custom-Auth".into()),
            model_prefixes: vec!["secure/".into()],
        };

        register_custom_provider(config).expect("registration should succeed");

        let provider = detect_custom_provider("secure/model-1").expect("should detect provider");
        let (header_name, header_value) = provider
            .auth_header("my-secret-key")
            .expect("should return auth header");
        assert_eq!(header_name.as_ref(), "X-Custom-Auth");
        assert_eq!(header_value.as_ref(), "my-secret-key");
    }

    #[test]
    #[serial(outbound_policy)]
    fn custom_provider_with_no_auth() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: "local-provider".into(),
            base_url: "http://localhost:8080/v1".into(),
            auth_header: AuthHeaderFormat::None,
            model_prefixes: vec!["local/".into()],
        };

        register_custom_provider(config).expect("registration should succeed");

        let provider = detect_custom_provider("local/model").expect("should detect provider");
        assert!(
            provider.auth_header("unused").is_none(),
            "no-auth provider should return None"
        );
    }

    #[test]
    #[serial(outbound_policy)]
    fn custom_provider_bearer_auth() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: "bearer-provider".into(),
            base_url: "https://api.bearer.com/v1".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["bearer/".into()],
        };

        register_custom_provider(config).expect("registration should succeed");

        let provider = detect_custom_provider("bearer/model").expect("should detect provider");
        let (header_name, header_value) = provider.auth_header("my-token").expect("should return auth header");
        assert_eq!(header_name.as_ref(), "Authorization");
        assert_eq!(header_value.as_ref(), "Bearer my-token");
    }

    #[test]
    #[serial(outbound_policy)]
    fn register_replaces_existing_provider() {
        let _guard = setup();

        let config1 = CustomProviderConfig {
            name: "updatable".into(),
            base_url: "https://old.example.com/v1".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["upd/".into()],
        };
        register_custom_provider(config1).expect("first registration should succeed");

        let config2 = CustomProviderConfig {
            name: "updatable".into(),
            base_url: "https://new.example.com/v1".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["upd/".into()],
        };
        register_custom_provider(config2).expect("second registration should succeed");

        let provider = detect_custom_provider("upd/model").expect("should detect provider");
        assert_eq!(
            provider.base_url(),
            "https://new.example.com/v1",
            "should use the updated config"
        );
    }

    const INVALID_AUTH_HEADER_NAMES: [&str; 10] = [
        "",
        " ",
        "X Api Key",
        "X:Api-Key",
        " X-Api-Key",
        "X-Api-Key ",
        "X\tApi-Key",
        "X-Api-Key\r\nOther",
        "X-Ünicode",
        "X-\0",
    ];

    #[test]
    #[serial(outbound_policy)]
    fn validation_rejects_invalid_auth_header_names_before_registration() {
        let _guard = setup();

        for header_name in INVALID_AUTH_HEADER_NAMES {
            let error = register_custom_provider(CustomProviderConfig {
                name: "header-validation".into(),
                base_url: "https://header-validation.example/v1".into(),
                auth_header: AuthHeaderFormat::ApiKey(header_name.into()),
                model_prefixes: vec!["header-validation/".into()],
            })
            .expect_err("invalid authentication header names must fail at registration");

            assert!(matches!(error, LiterLlmError::BadRequest { status: 400, .. }));
            assert!(
                detect_custom_provider("header-validation/model").is_none(),
                "invalid header {header_name:?} must not add a provider"
            );
            assert!(
                registry().is_empty(),
                "invalid configuration must not mutate the registry"
            );
        }
    }

    #[test]
    #[serial(outbound_policy)]
    fn invalid_auth_header_replacement_preserves_existing_provider() {
        let _guard = setup();
        register_custom_provider(CustomProviderConfig {
            name: "header-preserved".into(),
            base_url: "https://old-header.example/v1".into(),
            auth_header: AuthHeaderFormat::ApiKey("X-Api-Key".into()),
            model_prefixes: vec!["header-preserved/".into()],
        })
        .expect("original provider should register");

        for header_name in INVALID_AUTH_HEADER_NAMES {
            let error = register_custom_provider(CustomProviderConfig {
                name: "header-preserved".into(),
                base_url: "https://replacement-header.example/v1".into(),
                auth_header: AuthHeaderFormat::ApiKey(header_name.into()),
                model_prefixes: vec!["header-replacement/".into()],
            })
            .expect_err("an invalid authentication header must not replace a valid provider");

            assert!(matches!(error, LiterLlmError::BadRequest { status: 400, .. }));
            let provider = detect_custom_provider("header-preserved/model")
                .expect("original model prefix must still route to the provider");
            assert_eq!(provider.name(), "header-preserved");
            assert_eq!(provider.base_url(), "https://old-header.example/v1");
            let (name, value) = provider
                .auth_header("fixture-value")
                .expect("original auth must remain");
            assert_eq!(name.as_ref(), "X-Api-Key");
            assert_eq!(value.as_ref(), "fixture-value");
            assert!(
                detect_custom_provider("header-replacement/model").is_none(),
                "rejected replacement must not change model routing"
            );
            assert_eq!(registry().len(), 1);
        }
    }

    #[test]
    #[serial(outbound_policy)]
    fn validation_preserves_valid_auth_header_names() {
        let _guard = setup();

        for header_name in ["X-Api-Key", "aUtHoRiZaTiOn", "x!#$%&'*+-.^_`|~0123456789"] {
            register_custom_provider(CustomProviderConfig {
                name: "valid-header".into(),
                base_url: "https://valid-header.example/v1".into(),
                auth_header: AuthHeaderFormat::ApiKey(header_name.into()),
                model_prefixes: vec!["valid-header/".into()],
            })
            .expect("valid HTTP token header names must still register");

            let provider = detect_custom_provider("valid-header/model").expect("provider must route");
            let (name, value) = provider.auth_header("fixture-value").expect("custom auth must remain");
            assert_eq!(name.as_ref(), header_name, "validation must not rewrite the name");
            assert_eq!(value.as_ref(), "fixture-value");
        }
    }

    #[test]
    fn validation_rejects_empty_name() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: String::new(),
            base_url: "https://example.com".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["x/".into()],
        };
        let result = register_custom_provider(config);
        assert!(result.is_err(), "should reject empty name");
    }

    #[test]
    fn validation_rejects_empty_base_url() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: "valid-name".into(),
            base_url: String::new(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec!["x/".into()],
        };
        let result = register_custom_provider(config);
        assert!(result.is_err(), "should reject empty base_url");
    }

    #[test]
    fn validation_rejects_no_prefixes() {
        let _guard = setup();

        let config = CustomProviderConfig {
            name: "valid-name".into(),
            base_url: "https://example.com".into(),
            auth_header: AuthHeaderFormat::Bearer,
            model_prefixes: vec![],
        };
        let result = register_custom_provider(config);
        assert!(result.is_err(), "should reject empty model_prefixes");
    }

    #[test]
    fn config_serde_round_trip() {
        let config = CustomProviderConfig {
            name: "serde-test".into(),
            base_url: "https://example.com/v1".into(),
            auth_header: AuthHeaderFormat::ApiKey("X-Api-Key".into()),
            model_prefixes: vec!["serde/".into()],
        };

        let json = serde_json::to_string(&config).expect("should serialize");
        let parsed: CustomProviderConfig = serde_json::from_str(&json).expect("should deserialize");

        assert_eq!(parsed.name, "serde-test");
        assert_eq!(parsed.base_url, "https://example.com/v1");
        assert_eq!(parsed.model_prefixes, vec!["serde/"]);
    }

    /// A minimal adapter: a name, a base URL and OpenAI-shaped URLs.
    struct StubAdapter {
        name: &'static str,
        base_url: &'static str,
    }

    impl crate::provider::ProviderAdapter for StubAdapter {
        fn name(&self) -> &str {
            self.name
        }

        fn base_url(&self) -> &str {
            self.base_url
        }

        fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
            format!("{}{endpoint_path}", self.base_url)
        }
    }

    #[test]
    #[serial(outbound_policy)]
    fn a_registry_entry_claims_models_without_the_global_registry() {
        let _guard = setup();
        let custom = ProviderRegistry::new();
        custom
            .register(CustomProviderConfig::new("acme", "https://api.acme.example/v1").with_model_prefix("acme-"))
            .expect("registration should succeed");
        custom
            .register_adapter(Arc::new(StubAdapter {
                name: "gateway",
                base_url: "https://gateway.example/v1",
            }))
            .expect("adapter registration should succeed");

        let config = custom
            .detect("acme-7b")
            .expect("the config entry claims the prefix it names");
        assert_eq!(config.name(), "acme");
        assert_eq!(config.base_url(), "https://api.acme.example/v1");

        let adapter = custom
            .detect("gateway/model")
            .expect("the adapter entry claims its own name prefix");
        assert_eq!(adapter.name(), "gateway");
        assert_eq!(adapter.base_url(), "https://gateway.example/v1");
        assert_eq!(
            adapter.strip_model_prefix("gateway/model"),
            "model",
            "the adapter's prefix is stripped like a custom provider's"
        );

        assert!(custom.detect("gpt-4").is_none(), "an unclaimed model resolves nowhere");
        assert!(
            detect_custom_provider("acme-7b").is_none(),
            "a registry registration does not reach the process-wide registry"
        );
        assert!(registry().is_empty(), "the process-wide registry is untouched");
    }

    #[test]
    #[serial(outbound_policy)]
    fn a_client_registry_answers_before_the_process_wide_one() {
        let _guard = setup();
        register_custom_provider(
            CustomProviderConfig::new("shared", "https://global.example/v1").with_model_prefix("acme/"),
        )
        .expect("registration should succeed");
        let registry = ProviderRegistry::new();
        registry
            .register(CustomProviderConfig::new("mine", "https://mine.example/v1").with_model_prefix("acme/"))
            .expect("registration should succeed");

        let routed = detect_custom_provider_with(Some(&registry), "acme/model").expect("the registry claims the model");
        assert_eq!(routed.name(), "mine");
        let unrouted = detect_custom_provider_with(None, "acme/model").expect("the global entry claims the model");
        assert_eq!(unrouted.name(), "shared");
        let untouched = detect_custom_provider_with(Some(&registry), "other/model");
        assert!(untouched.is_none(), "neither registry claims the model");
    }

    #[test]
    #[serial(outbound_policy)]
    fn registry_register_validates_and_unregister_removes() {
        let _guard = setup();
        let registry = ProviderRegistry::new();

        let invalid = registry.register(CustomProviderConfig::new("acme", "https://api.acme.example/v1"));
        assert!(invalid.is_err(), "a provider with no model prefix is refused");
        assert!(registry.get("acme").is_none(), "a refused provider is not stored");

        let invalid_adapter = registry.register_adapter(Arc::new(StubAdapter {
            name: " ",
            base_url: "https://gateway.example/v1",
        }));
        assert!(invalid_adapter.is_err(), "an adapter with no name is refused");

        registry
            .register(CustomProviderConfig::new("acme", "https://api.acme.example/v1").with_model_prefix("acme-"))
            .expect("registration should succeed");
        let stored = registry.get("acme").expect("the entry is stored under its name");
        assert_eq!(stored.base_url(), "https://api.acme.example/v1");

        registry
            .register(CustomProviderConfig::new("acme", "https://api.acme2.example/v1").with_model_prefix("acme2-"))
            .expect("reregistration should succeed");
        assert_eq!(
            registry.get("acme").expect("one entry").base_url(),
            "https://api.acme2.example/v1"
        );
        assert!(
            registry.detect("acme-7b").is_none(),
            "the replaced prefix no longer routes"
        );
        assert!(registry.detect("acme2-7b").is_some(), "the new prefix routes");

        assert!(registry.unregister("acme").expect("unregister should succeed"));
        assert!(!registry.unregister("acme").expect("unregister should succeed"));
        assert!(
            registry.detect("acme2-7b").is_none(),
            "an unregistered provider routes nothing"
        );
    }

    #[test]
    #[serial(outbound_policy)]
    fn from_global_copies_the_entries_and_keeps_them_when_the_global_one_changes() {
        let _guard = setup();
        register_custom_provider(
            CustomProviderConfig::new("snapshot", "https://snapshot.example/v1").with_model_prefix("snap-"),
        )
        .expect("registration should succeed");
        let registry = ProviderRegistry::from_global();

        unregister_custom_provider("snapshot").expect("unregister should succeed");
        assert!(
            detect_custom_provider("snap-1").is_none(),
            "the process-wide registry lost the entry"
        );
        let copied = registry.get("snapshot").expect("the copy keeps the entry");
        assert_eq!(copied.base_url(), "https://snapshot.example/v1");
        assert!(registry.detect("snap-1").is_some(), "the copy still routes");
    }

    #[test]
    fn the_config_builders_default_to_bearer_auth_and_no_prefixes() {
        let config = CustomProviderConfig::new("acme", "https://api.acme.example/v1");
        assert_eq!(config.name, "acme");
        assert_eq!(config.base_url, "https://api.acme.example/v1");
        assert!(matches!(config.auth_header, AuthHeaderFormat::Bearer));
        assert!(config.model_prefixes.is_empty());

        let config = config
            .with_model_prefix("acme-")
            .with_model_prefix("acme/")
            .with_auth_header(AuthHeaderFormat::ApiKey("X-Api-Key".into()));
        assert_eq!(config.model_prefixes, vec!["acme-", "acme/"]);
        assert!(matches!(config.auth_header, AuthHeaderFormat::ApiKey(_)));
    }
}
