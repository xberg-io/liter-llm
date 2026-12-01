use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::Router;
use liter_llm::observability::UsageSinkErased;
use liter_llm::tenant::KeyResolver;

use liter_llm_proxy::auth::KeyStore;
use liter_llm_proxy::config::ProxyConfig;
use liter_llm_proxy::file_store::FileStore;
use liter_llm_proxy::routes::build_router;
use liter_llm_proxy::secrets::{EnvVarSecretManager, SecretManagerRegistry};
use liter_llm_proxy::service_pool::ServicePool;
use liter_llm_proxy::state::AppState;

/// A lightweight test proxy that builds an axum `Router` from config without
/// binding to a network port.  Tests call `router()` and use
/// `tower::ServiceExt::oneshot` for request dispatch.
pub struct TestProxy {
    state: AppState,
}

impl TestProxy {
    /// Create a proxy whose single model (`test-model`) points at
    /// `mock_url` and accepts `Bearer sk-master` or `Bearer sk-test`.
    #[allow(dead_code)]
    pub fn new(mock_url: &str) -> Self {
        Self::with_config(default_config(mock_url))
    }

    /// Create a proxy with a fully customised configuration.
    pub fn with_config(config: ProxyConfig) -> Self {
        let service_pool = ServicePool::from_config(&config, None).expect("ServicePool::from_config");
        let key_store = KeyStore::from_config(config.general.master_key.clone(), &config.keys);
        let file_store = FileStore::from_config(config.files.as_ref().unwrap_or(&Default::default()))
            .expect("FileStore::from_config");

        let key_store = Arc::new(key_store);
        let service_pool = Arc::new(service_pool);
        let state = AppState {
            key_store: key_store.clone(),
            key_resolver: key_store,
            guardrails: service_pool.guardrails(),
            service_pool,
            file_store: Arc::new(file_store),
            config: Arc::new(ArcSwap::new(Arc::new(config))),
            secret_registry: Arc::new(
                SecretManagerRegistry::builder()
                    .register("env", Arc::new(EnvVarSecretManager::new()))
                    .default_backend(Arc::new(EnvVarSecretManager::new()))
                    .build(),
            ),
            shutdown: None,
            readiness_probes: Default::default(),
            usage_sink: None,
        };

        Self { state }
    }

    /// Create a proxy with injected key resolver and/or usage sink.
    ///
    /// Both overrides are optional: pass `None` to keep the default behaviour.
    #[allow(dead_code)]
    pub fn with_injection(
        mock_url: &str,
        key_resolver: Option<Arc<dyn KeyResolver>>,
        usage_sink: Option<Arc<dyn UsageSinkErased>>,
    ) -> Self {
        Self::with_config_and_injection(default_config(mock_url), key_resolver, usage_sink)
    }

    /// Create a proxy from a custom configuration, plus injected key resolver
    /// and/or usage sink. Pass `None` to keep the configuration's own resolver.
    #[allow(dead_code)]
    pub fn with_config_and_injection(
        config: ProxyConfig,
        key_resolver: Option<Arc<dyn KeyResolver>>,
        usage_sink: Option<Arc<dyn UsageSinkErased>>,
    ) -> Self {
        let service_pool = ServicePool::from_config(&config, usage_sink.clone()).expect("ServicePool::from_config");
        let key_store = KeyStore::from_config(config.general.master_key.clone(), &config.keys);
        let file_store = FileStore::from_config(config.files.as_ref().unwrap_or(&Default::default()))
            .expect("FileStore::from_config");

        let key_store = Arc::new(key_store);
        let resolver: Arc<dyn KeyResolver> = key_resolver.unwrap_or_else(|| key_store.clone() as Arc<dyn KeyResolver>);

        let service_pool = Arc::new(service_pool);
        let state = AppState {
            key_store,
            key_resolver: resolver,
            guardrails: service_pool.guardrails(),
            service_pool,
            file_store: Arc::new(file_store),
            config: Arc::new(ArcSwap::new(Arc::new(config))),
            secret_registry: Arc::new(
                SecretManagerRegistry::builder()
                    .register("env", Arc::new(EnvVarSecretManager::new()))
                    .default_backend(Arc::new(EnvVarSecretManager::new()))
                    .build(),
            ),
            shutdown: None,
            readiness_probes: Default::default(),
            usage_sink,
        };

        Self { state }
    }

    /// Return the assembled axum router, ready for `oneshot()`.
    pub fn router(&self) -> Router {
        build_router(self.state.clone())
    }
}

/// Build a default `ProxyConfig` suitable for most integration tests.
///
/// - master key: `sk-master`
/// - virtual key: `sk-test` (access to `test-model`)
/// - one model: `test-model` backed by `openai/gpt-4o` at `mock_url`
#[allow(dead_code)]
pub fn default_config(mock_url: &str) -> ProxyConfig {
    ProxyConfig::from_toml_str(&format!(
        r#"
[general]
master_key = "sk-master"

[[models]]
name = "test-model"
provider_model = "openai/gpt-4o"
api_key = "sk-upstream"
base_url = "{mock_url}"

[[keys]]
key = "sk-test"
description = "integration test virtual key"
models = ["test-model"]
"#
    ))
    .expect("default_config TOML")
}

/// Build an empty `ProxyConfig` with no models and no keys.
#[allow(dead_code)]
pub fn empty_config() -> ProxyConfig {
    ProxyConfig::default()
}
