//! Type-state builder for [`DefaultClient`].
//!
//! Use [`ClientBuilder`] when you want compile-time enforcement that both an
//! API key and a provider name have been supplied before the client is
//! constructed.  Calling [`build`](ClientBuilder::build) without setting both
//! fields is a **compile error**, not a runtime error.
//!
//! [`ClientConfigBuilder`](super::config::ClientConfigBuilder) remains
//! available for cases where the key or provider are not known until runtime
//! (e.g. when loading from environment variables without an explicit provider
//! hint).
//!
//! # Examples
//!
//! ```rust,no_run
//! # #[cfg(any(feature = "native-http", feature = "wasm-http"))]
//! # {
//! use liter_llm::ClientBuilder;
//!
//! # async fn run() -> liter_llm::Result<()> {
//! let client = ClientBuilder::new()
//!     .api_key("sk-…")
//!     .provider("openai")
//!     .build()?;
//! # Ok(())
//! # }
//! # }
//! ```

use std::sync::Arc;
use std::time::Duration;

use secrecy::SecretString;

use crate::auth::CredentialProvider;
use crate::cost::PricingSource;
#[cfg(any(feature = "native-http", feature = "wasm-http"))]
use crate::error::Result;
use crate::http::transport::TransportConfig;
use crate::provider::OutboundPolicy;
#[cfg(feature = "tower")]
use crate::tower::{BudgetConfig, CacheConfig, CacheStore, InFlightLimitConfig, LlmHook, RateLimitConfig};

/// Marker: no API key has been set on this builder.
pub struct NoApiKey;
/// Marker: an API key has been set on this builder.
pub struct WithApiKey;
/// Marker: no provider has been set on this builder.
pub struct NoProvider;
/// Marker: a provider name (model hint) has been set on this builder.
pub struct WithProvider;

/// Type-state builder for [`DefaultClient`](super::DefaultClient).
///
/// The two type parameters `K` and `P` track whether the required fields have
/// been supplied:
///
/// - `K` is [`NoApiKey`] until [`api_key`](Self::api_key) is called, then
///   [`WithApiKey`].
/// - `P` is [`NoProvider`] until [`provider`](Self::provider) is called, then
///   [`WithProvider`].
///
/// [`build`](Self::build) is only available when both are [`WithApiKey`] and
/// [`WithProvider`].  Attempting to call it in any other state is a **compile
/// error**.
///
/// All optional knobs (`base_url`, `timeout`, `transport`, …) are available
/// at any point in the chain and do not affect the type-state.
///
/// # Examples
///
/// ```rust,no_run
/// # #[cfg(any(feature = "native-http", feature = "wasm-http"))]
/// # {
/// use liter_llm::ClientBuilder;
///
/// # async fn run() -> liter_llm::Result<()> {
/// let client = ClientBuilder::new()
///     .api_key("sk-…")
///     .provider("openai")
///     .timeout(std::time::Duration::from_secs(30))
///     .build()?;
/// # Ok(())
/// # }
/// # }
/// ```
#[must_use = "call .build() to construct the client"]
pub struct ClientBuilder<K = NoApiKey, P = NoProvider> {
    api_key: SecretString,
    provider_hint: String,
    base_url: Option<String>,
    timeout: Duration,
    connect_timeout: Duration,
    max_retries: u32,
    max_response_bytes: Option<usize>,
    blocked_networks: Option<Vec<String>>,
    outbound_policy: Option<Arc<OutboundPolicy>>,
    transport: TransportConfig,
    load_env: bool,
    credential_provider: Option<Arc<dyn CredentialProvider>>,
    pricing: Option<Arc<dyn PricingSource>>,
    #[cfg(feature = "tower")]
    cache_config: Option<CacheConfig>,
    #[cfg(feature = "tower")]
    cache_store: Option<Arc<dyn CacheStore>>,
    #[cfg(feature = "tower")]
    budget_config: Option<BudgetConfig>,
    #[cfg(feature = "tower")]
    hooks: Vec<Arc<dyn LlmHook>>,
    #[cfg(feature = "tower")]
    cooldown_duration: Option<Duration>,
    #[cfg(feature = "tower")]
    rate_limit_config: Option<RateLimitConfig>,
    #[cfg(feature = "tower")]
    in_flight_limit_config: Option<InFlightLimitConfig>,
    #[cfg(feature = "tower")]
    health_check_interval: Option<Duration>,
    #[cfg(feature = "tower")]
    enable_cost_tracking: bool,
    #[cfg(feature = "tower")]
    enable_tracing: bool,
    _key_state: std::marker::PhantomData<K>,
    _provider_state: std::marker::PhantomData<P>,
}

impl ClientBuilder<NoApiKey, NoProvider> {
    /// Create a new builder with no key and no provider set.
    ///
    /// Call [`api_key`](Self::api_key) and [`provider`](Self::provider) to
    /// advance the type state, then call [`build`] when both are set.
    pub fn new() -> Self {
        Self {
            api_key: SecretString::from(String::new()),
            provider_hint: String::new(),
            base_url: None,
            timeout: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(10),
            max_retries: 3,
            max_response_bytes: None,
            blocked_networks: None,
            outbound_policy: None,
            transport: TransportConfig::default(),
            load_env: false,
            credential_provider: None,
            pricing: None,
            #[cfg(feature = "tower")]
            cache_config: None,
            #[cfg(feature = "tower")]
            cache_store: None,
            #[cfg(feature = "tower")]
            budget_config: None,
            #[cfg(feature = "tower")]
            hooks: Vec::new(),
            #[cfg(feature = "tower")]
            cooldown_duration: None,
            #[cfg(feature = "tower")]
            rate_limit_config: None,
            #[cfg(feature = "tower")]
            in_flight_limit_config: None,
            #[cfg(feature = "tower")]
            health_check_interval: None,
            #[cfg(feature = "tower")]
            enable_cost_tracking: false,
            #[cfg(feature = "tower")]
            enable_tracing: false,
            _key_state: std::marker::PhantomData,
            _provider_state: std::marker::PhantomData,
        }
    }
}

impl Default for ClientBuilder<NoApiKey, NoProvider> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, P> ClientBuilder<K, P> {
    /// Set the API key for authentication.
    ///
    /// Accepts any value that converts into a [`SecretString`] (including
    /// `&str` and `String`).  The secret is zeroed on drop.
    ///
    /// Calling this method transitions the `K` type parameter from
    /// [`NoApiKey`] to [`WithApiKey`].
    pub fn api_key(self, key: impl Into<String>) -> ClientBuilder<WithApiKey, P> {
        ClientBuilder {
            api_key: SecretString::from(key.into()),
            provider_hint: self.provider_hint,
            base_url: self.base_url,
            timeout: self.timeout,
            connect_timeout: self.connect_timeout,
            max_retries: self.max_retries,
            max_response_bytes: self.max_response_bytes,
            blocked_networks: self.blocked_networks,
            outbound_policy: self.outbound_policy,
            transport: self.transport,
            load_env: self.load_env,
            credential_provider: self.credential_provider,
            pricing: self.pricing,
            #[cfg(feature = "tower")]
            cache_config: self.cache_config,
            #[cfg(feature = "tower")]
            cache_store: self.cache_store,
            #[cfg(feature = "tower")]
            budget_config: self.budget_config,
            #[cfg(feature = "tower")]
            hooks: self.hooks,
            #[cfg(feature = "tower")]
            cooldown_duration: self.cooldown_duration,
            #[cfg(feature = "tower")]
            rate_limit_config: self.rate_limit_config,
            #[cfg(feature = "tower")]
            in_flight_limit_config: self.in_flight_limit_config,
            #[cfg(feature = "tower")]
            health_check_interval: self.health_check_interval,
            #[cfg(feature = "tower")]
            enable_cost_tracking: self.enable_cost_tracking,
            #[cfg(feature = "tower")]
            enable_tracing: self.enable_tracing,
            _key_state: std::marker::PhantomData,
            _provider_state: self._provider_state,
        }
    }

    /// Set the provider by name or model-hint string.
    ///
    /// The string is forwarded to provider auto-detection in the same way
    /// that the `model_hint` argument to `DefaultClient::new` works.  Use
    /// a slash-prefixed name (e.g. `"openai"`, `"groq/llama3-70b"`,
    /// `"anthropic"`) or a bare model name.
    ///
    /// Calling this method transitions the `P` type parameter from
    /// [`NoProvider`] to [`WithProvider`].
    pub fn provider(self, provider_name: impl Into<String>) -> ClientBuilder<K, WithProvider> {
        ClientBuilder {
            api_key: self.api_key,
            provider_hint: provider_name.into(),
            base_url: self.base_url,
            timeout: self.timeout,
            connect_timeout: self.connect_timeout,
            max_retries: self.max_retries,
            max_response_bytes: self.max_response_bytes,
            blocked_networks: self.blocked_networks,
            outbound_policy: self.outbound_policy,
            transport: self.transport,
            load_env: self.load_env,
            credential_provider: self.credential_provider,
            pricing: self.pricing,
            #[cfg(feature = "tower")]
            cache_config: self.cache_config,
            #[cfg(feature = "tower")]
            cache_store: self.cache_store,
            #[cfg(feature = "tower")]
            budget_config: self.budget_config,
            #[cfg(feature = "tower")]
            hooks: self.hooks,
            #[cfg(feature = "tower")]
            cooldown_duration: self.cooldown_duration,
            #[cfg(feature = "tower")]
            rate_limit_config: self.rate_limit_config,
            #[cfg(feature = "tower")]
            in_flight_limit_config: self.in_flight_limit_config,
            #[cfg(feature = "tower")]
            health_check_interval: self.health_check_interval,
            #[cfg(feature = "tower")]
            enable_cost_tracking: self.enable_cost_tracking,
            #[cfg(feature = "tower")]
            enable_tracing: self.enable_tracing,
            _key_state: self._key_state,
            _provider_state: std::marker::PhantomData,
        }
    }

    /// Override the provider base URL for all requests.
    ///
    /// Trailing slashes are trimmed automatically.  When set, provider
    /// auto-detection is bypassed and all requests go to this URL.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        let url = url.into();
        self.base_url = Some(url.trim_end_matches('/').to_string());
        self
    }

    /// Set the per-request timeout (default: 60 s).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set the connect timeout (default: 10 s).
    ///
    /// A connection that does not open in this time is retried up to `max_retries` times.
    /// Zero is an error when the client is built, on every target. `wasm32` ignores any
    /// other value.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Set the maximum number of retries on 429 / 5xx responses (default: 3).
    pub fn max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    /// Limit retained HTTP bodies; successful streams keep their existing frame bounds.
    ///
    /// # Errors
    /// Returns an error when the limit is zero.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    pub fn max_response_bytes(mut self, limit: usize) -> Result<Self> {
        super::config::validate_response_limit(Some(limit))?;
        self.max_response_bytes = Some(limit);
        Ok(self)
    }

    /// Set the CIDR networks the client never connects to. See [`ClientConfig::blocked_networks`].
    ///
    /// A bad entry makes [`build`](ClientBuilder::build) return `LiterLlmError::BadRequest`.
    pub fn blocked_networks(mut self, networks: Vec<String>) -> Self {
        self.blocked_networks = Some(networks);
        self
    }

    /// Apply `policy` to this client instead of the process-wide outbound policy.
    ///
    /// See [`ClientConfigBuilder::outbound_policy`](super::config::ClientConfigBuilder::outbound_policy).
    pub fn outbound_policy(mut self, policy: Arc<OutboundPolicy>) -> Self {
        self.outbound_policy = Some(policy);
        self
    }

    /// Set HTTP connection pooling, TCP keepalive, DNS caching, and version selection.
    pub fn transport(mut self, config: TransportConfig) -> Self {
        self.transport = config;
        self
    }

    /// Enable or disable automatic API key loading from environment variables.
    ///
    /// When `true`, the client will attempt to read the provider's designated
    /// environment variable (e.g. `OPENAI_API_KEY`) if no key was set via
    /// [`api_key`](Self::api_key).  Defaults to `false` in [`ClientBuilder`]
    /// (unlike [`ClientConfigBuilder`](super::config::ClientConfigBuilder)
    /// which defaults to `true`) because the type-state design signals that
    /// the key should be provided explicitly.
    pub fn load_env(mut self, enabled: bool) -> Self {
        self.load_env = enabled;
        self
    }

    /// Set a dynamic credential provider for token-based or refreshable auth.
    ///
    /// When configured, the client calls `resolve()` before each request
    /// instead of using the static API key for authentication.
    pub fn credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credential_provider = Some(provider);
        self
    }

    /// Set a caller-supplied pricing source for cost accounting.
    ///
    /// Cost, budget and cost-rate-limit middleware consult the source before
    /// the embedded catalog, falling back to the catalog when it returns
    /// `None`. See [`PricingSource`].
    pub fn pricing_source(mut self, source: Arc<dyn PricingSource>) -> Self {
        self.pricing = Some(source);
        self
    }

    /// Set the response cache configuration for the Tower middleware stack.
    #[cfg(feature = "tower")]
    pub fn cache(mut self, config: CacheConfig) -> Self {
        self.cache_config = Some(config);
        self
    }

    /// Set a custom cache store backend for the Tower cache middleware.
    #[cfg(feature = "tower")]
    pub fn cache_store(mut self, store: Arc<dyn CacheStore>) -> Self {
        self.cache_store = Some(store);
        self
    }

    /// Set the budget enforcement configuration for the Tower middleware stack.
    #[cfg(feature = "tower")]
    pub fn budget(mut self, config: BudgetConfig) -> Self {
        self.budget_config = Some(config);
        self
    }

    /// Add a single hook to the Tower hooks middleware stack.
    #[cfg(feature = "tower")]
    pub fn hook(mut self, hook: Arc<dyn LlmHook>) -> Self {
        self.hooks.push(hook);
        self
    }

    /// Set the full list of hooks for the Tower hooks middleware stack.
    #[cfg(feature = "tower")]
    pub fn hooks(mut self, hooks: Vec<Arc<dyn LlmHook>>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Set the cooldown duration after transient errors.
    #[cfg(feature = "tower")]
    pub fn cooldown(mut self, duration: Duration) -> Self {
        self.cooldown_duration = Some(duration);
        self
    }

    /// Set per-model rate limiting configuration.
    #[cfg(feature = "tower")]
    pub fn rate_limit(mut self, config: RateLimitConfig) -> Self {
        self.rate_limit_config = Some(config);
        self
    }

    /// Set the global per-client in-flight provider request limit.
    #[cfg(feature = "tower")]
    pub fn in_flight_limit(mut self, config: InFlightLimitConfig) -> Self {
        self.in_flight_limit_config = Some(config);
        self
    }

    /// Set the background health check interval.
    #[cfg(feature = "tower")]
    pub fn health_check(mut self, interval: Duration) -> Self {
        self.health_check_interval = Some(interval);
        self
    }

    /// Enable or disable per-request cost tracking.
    #[cfg(feature = "tower")]
    pub fn cost_tracking(mut self, enabled: bool) -> Self {
        self.enable_cost_tracking = enabled;
        self
    }

    /// Enable or disable OpenTelemetry-compatible tracing spans.
    #[cfg(feature = "tower")]
    pub fn tracing(mut self, enabled: bool) -> Self {
        self.enable_tracing = enabled;
        self
    }
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl ClientBuilder<WithApiKey, WithProvider> {
    /// Consume the builder and construct a [`DefaultClient`](super::DefaultClient).
    ///
    /// This method is only available when both [`api_key`](ClientBuilder::api_key)
    /// and [`provider`](ClientBuilder::provider) have been called.  The
    /// compiler enforces this at the type level.
    ///
    /// # Errors
    ///
    /// Returns `LiterLlmError::Authentication` if the provider requires an
    /// environment variable that is unset (only relevant when the API key
    /// supplied via [`api_key`] is an empty string and `load_env` is `true`).
    ///
    /// Returns `LiterLlmError::Http` if the underlying HTTP client cannot be
    /// constructed.
    pub fn build(self) -> Result<super::DefaultClient> {
        use super::config::ClientConfig;

        let config = ClientConfig {
            api_key: self.api_key,
            base_url: self.base_url,
            timeout: self.timeout,
            connect_timeout: self.connect_timeout,
            max_retries: self.max_retries,
            max_response_bytes: self.max_response_bytes,
            blocked_networks: self.blocked_networks,
            outbound_policy: self.outbound_policy,
            extra_headers: Vec::new(),
            credential_provider: self.credential_provider,
            automatic_credential_provider: None,
            provider_adapter: None,
            provider_registry: None,
            reasoning: None,
            adapt_tool_schemas: true,
            pricing: self.pricing,
            load_env: self.load_env,
            transport: self.transport,
            http_transport: None,
            http_stream_transport: None,
            http_retry_policy: crate::http::retry::HttpRetryPolicy::default(),
            bedrock_region: None,
            bedrock_cross_region_prefix: None,
            bedrock_access_key_id: None,
            bedrock_secret_access_key: None,
            bedrock_session_token: None,
            #[cfg(feature = "tower")]
            cache_config: self.cache_config,
            #[cfg(feature = "tower")]
            cache_store: self.cache_store,
            #[cfg(feature = "tower")]
            budget_config: self.budget_config,
            #[cfg(feature = "tower")]
            hooks: self.hooks,
            #[cfg(feature = "tower")]
            cooldown_duration: self.cooldown_duration,
            #[cfg(feature = "tower")]
            rate_limit_config: self.rate_limit_config,
            #[cfg(feature = "tower")]
            in_flight_limit_config: self.in_flight_limit_config,
            #[cfg(feature = "tower")]
            health_check_interval: self.health_check_interval,
            #[cfg(feature = "tower")]
            enable_cost_tracking: self.enable_cost_tracking,
            #[cfg(feature = "tower")]
            enable_tracing: self.enable_tracing,
        };

        let hint = if self.provider_hint.is_empty() {
            None
        } else {
            Some(self.provider_hint.as_str())
        };

        super::DefaultClient::new(config, hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ClientConfigBuilder;

    #[test]
    fn the_default_connect_timeout_is_ten_seconds() {
        assert_eq!(ClientBuilder::new().connect_timeout, Duration::from_secs(10));
    }

    #[test]
    fn the_typed_builder_and_the_config_builder_share_the_default_connect_timeout() {
        assert_eq!(
            ClientBuilder::new().connect_timeout,
            ClientConfigBuilder::new("sk-test").build().connect_timeout
        );
    }

    struct NoPricing;

    impl PricingSource for NoPricing {
        fn price(&self, _model: &str) -> Option<crate::cost::ModelPricing> {
            None
        }
    }

    #[test]
    fn the_pricing_source_is_unset_by_default_and_reaches_the_config() {
        assert!(ClientBuilder::new().pricing.is_none());
        assert!(ClientConfigBuilder::new("sk-test").build().pricing_source().is_none());

        let source: Arc<dyn PricingSource> = Arc::new(NoPricing);
        let builder = ClientBuilder::new().pricing_source(Arc::clone(&source));
        let configured = builder.pricing.as_ref().expect("builder must retain the source");
        assert!(Arc::ptr_eq(configured, &source));

        let config = ClientConfigBuilder::new("sk-test").pricing_source(source).build();
        assert!(config.pricing_source().is_some());
    }

    // `api_key()` and `provider()` each make a new builder of another type. The value set before
    // the call must reach the built client, not the 10 s default.

    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    #[test]
    fn a_connect_timeout_set_before_api_key_reaches_the_client() {
        let client = ClientBuilder::new()
            .provider("openai")
            .connect_timeout(Duration::from_secs(3))
            .api_key("sk-test")
            .build()
            .expect("build the client");
        assert_eq!(client.config.connect_timeout, Duration::from_secs(3));
    }

    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    #[test]
    fn a_connect_timeout_set_before_provider_reaches_the_client() {
        let client = ClientBuilder::new()
            .api_key("sk-test")
            .connect_timeout(Duration::from_secs(3))
            .provider("openai")
            .build()
            .expect("build the client");
        assert_eq!(client.config.connect_timeout, Duration::from_secs(3));
    }

    fn networks() -> Vec<String> {
        vec!["169.254.0.0/16".to_owned(), "64:ff9b::/96".to_owned()]
    }

    #[test]
    fn the_blocked_networks_are_unset_by_default() {
        assert!(ClientBuilder::new().blocked_networks.is_none());
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn blocked_networks_set_on_the_builder_reach_the_client() {
        let client = ClientBuilder::new()
            .api_key("sk-test")
            .provider("openai")
            .blocked_networks(networks())
            .build()
            .expect("build the client");
        assert_eq!(client.config.blocked_networks, Some(networks()));
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn blocked_networks_set_before_api_key_and_provider_reach_the_client() {
        let client = ClientBuilder::new()
            .blocked_networks(networks())
            .provider("openai")
            .api_key("sk-test")
            .build()
            .expect("build the client");
        assert_eq!(client.config.blocked_networks, Some(networks()));
    }

    #[cfg(feature = "native-http")]
    #[test]
    fn outbound_policy_set_on_the_builder_reaches_the_client() {
        let client = ClientBuilder::new()
            .api_key("sk-test")
            .provider("openai")
            .outbound_policy(Arc::new(OutboundPolicy::DenyPrivate))
            .build()
            .expect("build the client");
        assert!(
            client
                .config
                .outbound_policy()
                .is_some_and(|policy| matches!(policy.as_ref(), OutboundPolicy::DenyPrivate)),
            "the type-state builder must carry the policy onto the client"
        );
    }

    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    #[test]
    fn a_bad_blocked_network_fails_the_build_and_names_the_value() {
        let error = ClientBuilder::new()
            .api_key("sk-test")
            .provider("openai")
            .blocked_networks(vec!["not-a-network".to_owned()])
            .build()
            .err()
            .expect("a bad entry must be refused");
        match error {
            crate::error::LiterLlmError::BadRequest { message, .. } => {
                assert!(message.contains("not-a-network"), "{message}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }
}
