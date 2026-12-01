use std::sync::Arc;
use std::time::Duration;

use secrecy::SecretString;

use crate::auth::CredentialProvider;
use crate::cost::PricingSource;
#[cfg(any(feature = "native-http", feature = "wasm-http"))]
use crate::error::{LiterLlmError, Result};
use crate::http::retry::HttpRetryPolicy;
use crate::http::transport::{HttpTransport, TransportConfig};
use crate::provider::{OutboundPolicy, ProviderAdapter, ProviderRegistry};
#[cfg(feature = "tower")]
use crate::tower::{BudgetConfig, CacheConfig, CacheStore, InFlightLimitConfig, LlmHook, RateLimitConfig};

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
pub(crate) fn validate_response_limit(limit: Option<usize>) -> Result<()> {
    if limit == Some(0) {
        return Err(LiterLlmError::BadRequest {
            message: "max_response_bytes must be nonzero".into(),
            status: 400,
            upstream: None,
        });
    }
    Ok(())
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
pub(crate) fn validate_connect_timeout(timeout: Duration) -> Result<()> {
    if timeout.is_zero() {
        return Err(LiterLlmError::BadRequest {
            message: "connect_timeout must be greater than zero".into(),
            status: 400,
            upstream: None,
        });
    }
    Ok(())
}

/// Configuration for an LLM client.
///
/// `api_key` is stored as a [`SecretString`] so it is zeroed on drop and never
/// printed accidentally.  Access it via [`secrecy::ExposeSecret`].
#[derive(Clone)]
#[non_exhaustive]
pub struct ClientConfig {
    /// API key for authentication (stored as a secret).
    pub api_key: SecretString,
    /// Override base URL.  When set, all requests go here regardless of model
    /// name, and provider auto-detection is skipped.  The model is sent
    /// verbatim, except that a leading `X/` is stripped when `X` is the
    /// provider named by the `model_hint` passed at construction
    /// (`"openai"` strips `openai/gpt-4o-mini` to `gpt-4o-mini`).
    pub base_url: Option<String>,
    /// Request timeout.
    ///
    /// A call that returns one reply fails when the whole request takes longer than this. A stream
    /// fails when no data arrives for this long, so a stream can run for any total time while chunks
    /// keep arriving.
    pub timeout: Duration,
    /// Connect timeout.
    ///
    /// A connection that does not open in this time fails with a connect timeout. The server
    /// never saw the request, so the client sends it again, up to `max_retries` times. The request
    /// `timeout` still ends the call when it is shorter. Zero is an error when the client is
    /// created, on every target. `wasm32` ignores any other value.
    pub connect_timeout: Duration,
    /// Maximum number of retries on 429 / 5xx responses.
    pub max_retries: u32,
    /// Optional maximum retained HTTP response body size; None preserves unbounded reads.
    pub max_response_bytes: Option<usize>,
    /// CIDR networks the client never connects to, such as `"169.254.0.0/16"`.
    ///
    /// The client checks every address a host name resolves to when it opens the connection, and
    /// an IP-literal host before it sends the request. An IPv6 address that carries an IPv4 address
    /// is checked as that IPv4 address too, and an ISATAP address is always refused. A list turns
    /// proxies off. `None` or an empty list sets no rule. `wasm32` refuses a list that is not empty.
    ///
    /// Only the client this crate builds checks a host name's addresses: a caller-supplied
    /// transport has no guarded resolver, so setting a list together with one is refused at
    /// construction.
    pub blocked_networks: Option<Vec<String>>,
    /// The outbound policy this client applies, when it sets one.
    ///
    /// Set through [`ClientConfigBuilder::outbound_policy`]. When set, URL validation, the
    /// guarded DNS resolver and this client's credential fetchers use it instead of the
    /// process-wide policy that
    /// [`set_outbound_policy`](crate::provider::set_outbound_policy) installs. When `None`, the
    /// process-wide policy applies as before.
    ///
    /// [`ClientConfig::blocked_networks`] stays an additional filter: an address in that list is
    /// refused even where this policy would allow it.
    pub(crate) outbound_policy: Option<Arc<OutboundPolicy>>,
    /// Extra headers sent on every request.
    ///
    /// Use `Vec<(String, String)>` rather than `HashMap` to preserve insertion
    /// order and avoid non-deterministic iteration when building the reqwest
    /// `HeaderMap`.  Access via [`ClientConfig::headers`]; do not mutate
    /// directly from outside this crate.
    pub(crate) extra_headers: Vec<(String, String)>,
    /// Optional dynamic credential provider for token-based auth
    /// (Azure AD, Vertex OAuth2) or refreshable credentials (AWS STS).
    ///
    /// When set, the client calls `resolve()` before each request to obtain
    /// a fresh credential.  When `None`, the static `api_key` is used.
    pub credential_provider: Option<Arc<dyn CredentialProvider>>,

    /// The AWS credential chain installed automatically for a Bedrock client.
    ///
    /// Kept apart from [`Self::credential_provider`] so it is only consulted for
    /// Bedrock requests: a `provider/model` request to another provider on the
    /// same client keeps the static `api_key` and never resolves this chain.
    pub(crate) automatic_credential_provider: Option<Arc<dyn CredentialProvider>>,

    /// Provider adapter that serves every request of this client, when set.
    ///
    /// An adapter replaces provider selection: every model goes to it, and the built-in
    /// provider table is not consulted. `base_url` still moves it to another host. Set it
    /// through [`ClientConfigBuilder::provider_adapter`], or with
    /// [`DefaultClient::with_provider`](crate::DefaultClient::with_provider). See
    /// [`ProviderAdapter`] for the contract and the stability policy.
    pub(crate) provider_adapter: Option<Arc<dyn ProviderAdapter>>,

    /// The custom providers this client routes to, when set.
    ///
    /// A registry replaces nothing: provider detection consults it first, then the process-wide
    /// registry that [`register_custom_provider`](crate::register_custom_provider) writes, then
    /// the built-in providers. A client without one consults the process-wide registry only, as
    /// before. Set it through [`ClientConfigBuilder::provider_registry`].
    pub(crate) provider_registry: Option<Arc<ProviderRegistry>>,

    /// Whether the Azure deployment serves a reasoning model, when set.
    ///
    /// Azure names the request model after the deployment, and the operator chooses that
    /// name, so `chat-prod` hides an `o3` model. Set this through
    /// [`ClientConfigBuilder::reasoning`]. `None` keeps the name-prefix heuristic.
    pub(crate) reasoning: Option<bool>,

    /// Whether the client adapts tool parameter schemas to the provider's dialect.
    ///
    /// Set to `false` through
    /// [`ClientConfigBuilder::adapt_tool_schemas`](crate::client::ClientConfigBuilder::adapt_tool_schemas)
    /// to send every `tools[].function.parameters` schema as written. A `ProviderAdapter` never
    /// has its schemas adapted, whatever this is.
    pub adapt_tool_schemas: bool,

    /// Optional caller-supplied pricing source for cost accounting.
    ///
    /// Cost, budget and cost-rate-limit middleware consult this before the
    /// embedded catalog, so a client can apply negotiated rates or price
    /// models the catalog does not know. When `None`, those layers use the
    /// embedded catalog and any installed runtime overlay.
    ///
    /// Set via [`ClientConfigBuilder::pricing_source`] or
    /// [`ClientBuilder::pricing_source`](crate::ClientBuilder::pricing_source);
    /// read via [`ClientConfig::pricing_source`].
    pub(crate) pricing: Option<Arc<dyn PricingSource>>,

    /// Configuration for the response cache Tower middleware layer.
    ///
    /// When set, bindings and advanced Rust users can use this to construct
    /// a [`CacheLayer`](crate::tower::CacheLayer) in their Tower stack.
    #[cfg(feature = "tower")]
    pub cache_config: Option<CacheConfig>,

    /// Custom cache store backend for the cache Tower middleware layer.
    ///
    /// When set alongside `cache_config`, the cache layer will use this
    /// store instead of the default in-memory LRU.
    #[cfg(feature = "tower")]
    pub cache_store: Option<Arc<dyn CacheStore>>,

    /// Configuration for the budget enforcement Tower middleware layer.
    ///
    /// When set, bindings and advanced Rust users can use this to construct
    /// a [`BudgetLayer`](crate::tower::BudgetLayer) in their Tower stack.
    #[cfg(feature = "tower")]
    pub budget_config: Option<BudgetConfig>,

    /// User-defined hooks for the hooks Tower middleware layer.
    ///
    /// These hooks are invoked at request lifecycle points (pre-request,
    /// post-response, on-error) when a
    /// [`HooksLayer`](crate::tower::HooksLayer) is constructed from this
    /// config.
    #[cfg(feature = "tower")]
    pub hooks: Vec<Arc<dyn LlmHook>>,

    /// Cooldown duration after transient errors (rate limit, timeout, server error).
    /// When set, the client rejects requests with `ServiceUnavailable` during cooldown.
    #[cfg(feature = "tower")]
    pub cooldown_duration: Option<Duration>,

    /// Per-model rate limiting configuration (RPM/TPM).
    #[cfg(feature = "tower")]
    pub rate_limit_config: Option<RateLimitConfig>,

    /// Global per-client in-flight provider request limit.
    #[cfg(feature = "tower")]
    pub in_flight_limit_config: Option<InFlightLimitConfig>,

    /// Background health check interval. When set, periodically probes the provider
    /// and rejects requests when the provider is unhealthy.
    #[cfg(feature = "tower")]
    pub health_check_interval: Option<Duration>,

    /// Enable per-request cost tracking. Costs are accumulated atomically and
    /// logged via `tracing::info`.
    #[cfg(feature = "tower")]
    pub enable_cost_tracking: bool,

    /// Enable OpenTelemetry-compatible tracing spans for every request.
    #[cfg(feature = "tower")]
    pub enable_tracing: bool,

    /// Automatically load the API key from the provider's environment variable
    /// when no explicit key is provided.
    ///
    /// When `true` (the default) and `api_key` is empty, [`DefaultClient::new`]
    /// reads the provider's designated environment variable (e.g.
    /// `OPENAI_API_KEY` for OpenAI).  Set to `false` to suppress this behaviour
    /// and require the caller to supply the key explicitly.
    ///
    /// Has no effect on WASM targets, where `std::env::var` is unavailable.
    pub load_env: bool,

    /// HTTP transport configuration for connection pooling, DNS caching, and protocol selection.
    pub transport: TransportConfig,

    /// The transport that carries unary calls, when the caller supplied one.
    ///
    /// `None` builds the reqwest client this crate has always built. Set through
    /// [`ClientConfigBuilder::http_client`] or [`ClientConfigBuilder::http_transport`].
    ///
    /// A supplied transport bypasses the guarded DNS resolver and the no-redirect policy the
    /// built client carries. URL validation still runs on every request, against the process-wide
    /// [`OutboundPolicy`](crate::provider::OutboundPolicy). A non-empty
    /// [`ClientConfig::blocked_networks`] needs that resolver, so a client that sets both a
    /// supplied transport and blocked networks is refused at construction.
    pub(crate) http_transport: Option<Arc<dyn HttpTransport>>,

    /// The transport that carries streaming calls, when the caller supplied one.
    ///
    /// `None` reuses [`ClientConfig::http_transport`] when that is set, and builds the streaming
    /// reqwest client (a read timeout rather than a whole-request deadline) otherwise.
    pub(crate) http_stream_transport: Option<Arc<dyn HttpTransport>>,

    /// The HTTP-level retry and back-off policy for every request.
    ///
    /// Set through [`ClientConfigBuilder::http_retry_policy`]. The default keeps the crate's
    /// historical behavior: exponential from 1 s, capped at 30 s, jittered, retrying
    /// 429, 500, 502, 503, 504 and 529.
    pub(crate) http_retry_policy: HttpRetryPolicy,

    /// AWS region for the Bedrock provider (`bedrock/` model prefix).
    ///
    /// When unset, resolution falls back to `AWS_DEFAULT_REGION`, then
    /// `AWS_REGION`, then `us-east-1`.
    pub bedrock_region: Option<String>,
    /// Cross-region inference profile prefix for Bedrock (e.g. `"us"`).
    ///
    /// When unset, falls back to the `BEDROCK_CROSS_REGION` environment variable.
    pub bedrock_cross_region_prefix: Option<String>,
    /// Explicit AWS access key ID for Bedrock SigV4 signing.
    ///
    /// When unset, falls back to the `AWS_ACCESS_KEY_ID` environment variable.
    pub bedrock_access_key_id: Option<String>,
    /// Explicit AWS secret access key for Bedrock SigV4 signing.
    ///
    /// When unset, falls back to the `AWS_SECRET_ACCESS_KEY` environment variable.
    pub bedrock_secret_access_key: Option<String>,
    /// Explicit AWS session token for Bedrock SigV4 signing (temporary credentials).
    ///
    /// When unset, falls back to the `AWS_SESSION_TOKEN` environment variable.
    pub bedrock_session_token: Option<String>,
}

#[cfg_attr(alef, alef(skip))]
impl ClientConfig {
    /// The `base_url` override, or `None` when it is unset or an empty string.
    ///
    /// An empty string names no endpoint, so it counts as unset.
    pub(crate) fn effective_base_url(&self) -> Option<&str> {
        self.base_url.as_deref().filter(|url| !url.is_empty())
    }

    /// Create a config with the given API key and sensible defaults.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: SecretString::from(api_key.into()),
            base_url: None,
            timeout: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(10),
            max_retries: 3,
            max_response_bytes: None,
            blocked_networks: None,
            outbound_policy: None,
            extra_headers: Vec::new(),
            credential_provider: None,
            automatic_credential_provider: None,
            provider_adapter: None,
            provider_registry: None,
            reasoning: None,
            adapt_tool_schemas: true,
            pricing: None,
            load_env: true,
            transport: TransportConfig::default(),
            http_transport: None,
            http_stream_transport: None,
            http_retry_policy: HttpRetryPolicy::default(),
            bedrock_region: None,
            bedrock_cross_region_prefix: None,
            bedrock_access_key_id: None,
            bedrock_secret_access_key: None,
            bedrock_session_token: None,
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
        }
    }

    /// Return the extra headers as an ordered slice of `(name, value)` pairs.
    pub fn headers(&self) -> &[(String, String)] {
        &self.extra_headers
    }

    /// The caller-supplied pricing source, or `None` when cost accounting uses
    /// the embedded catalog and any installed runtime overlay.
    #[must_use]
    pub fn pricing_source(&self) -> Option<&Arc<dyn PricingSource>> {
        self.pricing.as_ref()
    }

    /// The caller-supplied unary transport, or `None` when the crate builds its own client.
    #[must_use]
    pub fn http_transport(&self) -> Option<&Arc<dyn HttpTransport>> {
        self.http_transport.as_ref()
    }

    /// The outbound policy this client applies, or `None` when it follows the process-wide policy.
    #[must_use]
    pub fn outbound_policy(&self) -> Option<&Arc<OutboundPolicy>> {
        self.outbound_policy.as_ref()
    }

    /// The caller-supplied streaming transport, or `None` when streaming reuses the unary
    /// transport or the crate builds its own client.
    #[must_use]
    pub fn http_stream_transport(&self) -> Option<&Arc<dyn HttpTransport>> {
        self.http_stream_transport.as_ref()
    }

    /// The HTTP-level retry and back-off policy.
    #[must_use]
    pub fn retry_policy(&self) -> &HttpRetryPolicy {
        &self.http_retry_policy
    }

    /// The adapter that serves every request of this client, when one is set.
    ///
    /// See [`ClientConfigBuilder::provider_adapter`].
    #[must_use]
    pub fn provider_adapter(&self) -> Option<&Arc<dyn ProviderAdapter>> {
        self.provider_adapter.as_ref()
    }

    /// Make `adapter` serve every request of this client.
    pub(crate) fn set_provider_adapter(&mut self, adapter: Arc<dyn ProviderAdapter>) {
        self.provider_adapter = Some(adapter);
    }

    /// The custom providers this client routes to, when one is set.
    ///
    /// See [`ClientConfigBuilder::provider_registry`].
    #[must_use]
    pub fn provider_registry(&self) -> Option<&Arc<ProviderRegistry>> {
        self.provider_registry.as_ref()
    }
}

/// Note: intentionally does *not* implement `Debug` so the secret key is never
/// accidentally logged via `{:?}`.
impl std::fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .extra_headers
            .iter()
            .map(|(k, _v)| (k.as_str(), "[redacted]"))
            .collect();
        let mut dbg = f.debug_struct("ClientConfig");
        dbg.field("api_key", &"[redacted]")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("max_retries", &self.max_retries)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("blocked_networks", &self.blocked_networks)
            .field("outbound_policy", &self.outbound_policy)
            .field("extra_headers", &redacted_headers)
            .field("load_env", &self.load_env)
            .field(
                "credential_provider",
                &self.credential_provider.as_ref().map(|_| "[configured]"),
            )
            .field(
                "provider_adapter",
                &self.provider_adapter.as_ref().map(|adapter| adapter.name()),
            )
            .field(
                "provider_registry",
                &self.provider_registry.as_ref().map(|registry| registry.as_ref()),
            )
            .field("reasoning", &self.reasoning)
            .field("pricing", &self.pricing.as_ref().map(|_| "[configured]"))
            .field("http_transport", &self.http_transport.as_ref().map(|_| "[configured]"))
            .field(
                "http_stream_transport",
                &self.http_stream_transport.as_ref().map(|_| "[configured]"),
            )
            .field("http_retry_policy", &self.http_retry_policy)
            .field("bedrock_region", &self.bedrock_region)
            .field("bedrock_cross_region_prefix", &self.bedrock_cross_region_prefix)
            .field(
                "bedrock_access_key_id",
                &self.bedrock_access_key_id.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "bedrock_secret_access_key",
                &self.bedrock_secret_access_key.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "bedrock_session_token",
                &self.bedrock_session_token.as_ref().map(|_| "[redacted]"),
            );

        dbg.field(
            "automatic_credential_provider",
            &self.automatic_credential_provider.as_ref().map(|_| "[configured]"),
        );

        #[cfg(feature = "tower")]
        {
            dbg.field("cache_config", &self.cache_config)
                .field("cache_store", &self.cache_store.as_ref().map(|_| "[configured]"))
                .field("budget_config", &self.budget_config)
                .field("hooks_count", &self.hooks.len())
                .field("cooldown_duration", &self.cooldown_duration)
                .field("rate_limit_config", &self.rate_limit_config)
                .field("in_flight_limit_config", &self.in_flight_limit_config)
                .field("health_check_interval", &self.health_check_interval)
                .field("enable_cost_tracking", &self.enable_cost_tracking)
                .field("enable_tracing", &self.enable_tracing);
        }

        dbg.finish()
    }
}

/// Builder for [`ClientConfig`].
///
/// Construct with [`ClientConfigBuilder::new`] and call builder methods to
/// customise the configuration, then call [`ClientConfigBuilder::build`] to
/// obtain a [`ClientConfig`].
#[must_use]
#[cfg_attr(alef, alef(skip))]
pub struct ClientConfigBuilder {
    pub(crate) config: ClientConfig,
}

#[cfg_attr(alef, alef(skip))]
impl ClientConfigBuilder {
    /// Create a new builder with the given API key and sensible defaults.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            config: ClientConfig::new(api_key),
        }
    }

    /// Create a builder with no explicit API key.
    ///
    /// `load_env` is `true` by default, so the key will be read from the
    /// provider's environment variable (e.g. `OPENAI_API_KEY`) at client
    /// construction time.  Call `.load_env(false)` to opt out.
    pub fn from_env() -> Self {
        Self {
            config: ClientConfig::new(""),
        }
    }

    /// Enable or disable automatic API key loading from environment variables.
    ///
    /// When `true` (the default) and no explicit `api_key` was provided,
    /// [`DefaultClient::new`] reads the provider's designated environment
    /// variable.  Set to `false` to require an explicit key.
    ///
    /// Has no effect on WASM targets.
    pub fn load_env(mut self, enabled: bool) -> Self {
        self.config.load_env = enabled;
        self
    }

    /// Override the provider base URL for all requests.
    ///
    /// The URL is automatically sanitized to remove any trailing slashes to
    /// ensure correct request path construction.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        let url = url.into();
        self.config.base_url = Some(url.trim_end_matches('/').to_string());
        self
    }

    /// Set the per-request timeout (default: 60 s).
    ///
    /// For a stream this is the longest silence allowed between two chunks, not a limit on the
    /// total time of the stream.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout;
        self
    }

    /// Set the connect timeout (default: 10 s).
    ///
    /// A connection that does not open in this time is retried up to `max_retries` times.
    /// A request that times out after the connection is open is sent once.
    /// Zero is an error when the client is created, on every target. `wasm32` ignores any
    /// other value.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.config.connect_timeout = timeout;
        self
    }

    /// Set the maximum number of retries on 429 / 5xx responses (default: 3).
    pub fn max_retries(mut self, retries: u32) -> Self {
        self.config.max_retries = retries;
        self
    }

    /// Limit retained HTTP bodies, including final errors from streaming requests.
    ///
    /// Successful token streams retain their existing per-frame bounds.
    ///
    /// # Errors
    /// Returns an error when the limit is zero.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    pub fn max_response_bytes(mut self, limit: usize) -> Result<Self> {
        validate_response_limit(Some(limit))?;
        self.config.max_response_bytes = Some(limit);
        Ok(self)
    }

    /// Set the CIDR networks the client never connects to. See [`ClientConfig::blocked_networks`].
    pub fn blocked_networks(mut self, networks: Vec<String>) -> Self {
        self.config.blocked_networks = Some(networks);
        self
    }

    /// Apply `policy` to this client instead of the process-wide outbound policy.
    ///
    /// URL validation, the guarded DNS resolver of the client this crate builds, and this
    /// client's credential fetchers use the policy. The process-wide policy still applies to
    /// clients that set none. [`blocked_networks`](Self::blocked_networks) stays an additional
    /// filter.
    ///
    /// A caller-supplied transport still replaces the resolver and the no-redirect policy, as it
    /// does for the process-wide policy; URL validation runs against this policy either way.
    pub fn outbound_policy(mut self, policy: Arc<OutboundPolicy>) -> Self {
        self.config.outbound_policy = Some(policy);
        self
    }

    /// Set a dynamic credential provider for token-based or refreshable auth.
    ///
    /// When configured, the client calls `resolve()` before each request
    /// instead of using the static `api_key` for authentication.
    pub fn credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.config.credential_provider = Some(provider);
        self
    }

    /// Serve every request of this client with `adapter`.
    ///
    /// The adapter replaces provider selection: every model goes to it, and `base_url` still
    /// moves it to another host. A `ManagedClient` built from this config applies its
    /// middleware stack around the adapter. See [`ProviderAdapter`].
    #[cfg_attr(alef, alef(skip))]
    pub fn provider_adapter(mut self, adapter: Arc<dyn ProviderAdapter>) -> Self {
        self.config.provider_adapter = Some(adapter);
        self
    }

    /// Route this client's custom providers through `registry`.
    ///
    /// Provider detection consults the registry first, then the process-wide registry that
    /// [`register_custom_provider`](crate::register_custom_provider) writes, then the built-in
    /// providers. A client without a registry consults the process-wide one only. The registry
    /// holds both config-defined providers and [`ProviderAdapter`] implementations, and an entry
    /// claimed by it outranks the built-in provider that a model name alone selects.
    ///
    /// A `model_hint` and a `base_url` still pin the client as they do without a registry: a bare
    /// model stays on the hinted provider, and a `base_url` sends every model to its host.
    #[cfg_attr(alef, alef(skip))]
    pub fn provider_registry(mut self, registry: Arc<ProviderRegistry>) -> Self {
        self.config.provider_registry = Some(registry);
        self
    }

    /// Declare whether the Azure deployment serves a reasoning model.
    ///
    /// Azure sends the deployment name as the request model, and the operator chooses that
    /// name, so a deployment called `chat-prod` can serve an `o3` model. Set this when the
    /// deployment serves an o-series or `gpt-5` model: `temperature` and `top_p` are removed
    /// and `max_tokens` becomes `max_completion_tokens`. When unset, the deployment name
    /// decides. Has no effect on providers other than Azure.
    pub fn reasoning(mut self, enabled: bool) -> Self {
        self.config.reasoning = Some(enabled);
        self
    }

    /// Send tool parameter schemas as written instead of adapting them to the provider's
    /// dialect (default: `true`, adapt them).
    ///
    /// The client rewrites `tools[].function.parameters` before the request transform: with
    /// `strict: true` an OpenAI-compatible schema is closed and every property is listed in
    /// `required`, a Gemini schema is rewritten into the `parameters` OpenAPI subset, and a tool
    /// name outside the provider's rule is a `BadRequest`. With this off, the caller's schema and
    /// tool names reach the provider unchanged. Tools supplied through `extra_body` are never
    /// adapted. See [`crate::provider::validate_tools`] to check a tool set without a request.
    pub fn adapt_tool_schemas(mut self, enabled: bool) -> Self {
        self.config.adapt_tool_schemas = enabled;
        self
    }

    /// Set a caller-supplied pricing source for cost accounting.
    ///
    /// Cost, budget and cost-rate-limit middleware consult the source before
    /// the embedded catalog, falling back to the catalog when it returns
    /// `None`. See [`PricingSource`].
    pub fn pricing_source(mut self, source: Arc<dyn PricingSource>) -> Self {
        self.config.pricing = Some(source);
        self
    }

    /// Add a custom header sent on every request.
    ///
    /// Returns an error if either `key` or `value` is not a valid HTTP header
    /// name / value.
    ///
    /// This method is only available when the `native-http` feature is enabled
    /// because header validation relies on `reqwest`'s header types.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    pub fn header(mut self, key: impl Into<String>, value: impl Into<String>) -> Result<Self> {
        let key = key.into();
        let value = value.into();

        reqwest::header::HeaderName::from_bytes(key.as_bytes()).map_err(|e| LiterLlmError::InvalidHeader {
            name: key.clone(),
            reason: e.to_string(),
        })?;

        reqwest::header::HeaderValue::from_str(&value).map_err(|e| LiterLlmError::InvalidHeader {
            name: key.clone(),
            reason: e.to_string(),
        })?;

        self.config.extra_headers.push((key, value));
        Ok(self)
    }

    /// Set the response cache configuration for the Tower middleware stack.
    ///
    /// When set, bindings and advanced Rust users can read this from the
    /// built [`ClientConfig`] to construct a
    /// [`CacheLayer`](crate::tower::CacheLayer).
    #[cfg(feature = "tower")]
    pub fn cache(mut self, config: CacheConfig) -> Self {
        self.config.cache_config = Some(config);
        self
    }

    /// Set a custom cache store backend for the Tower cache middleware.
    ///
    /// When set alongside [`cache`](Self::cache), the cache layer will use
    /// this store instead of the default in-memory LRU.
    #[cfg(feature = "tower")]
    pub fn cache_store(mut self, store: Arc<dyn CacheStore>) -> Self {
        self.config.cache_store = Some(store);
        self
    }

    /// Set the budget enforcement configuration for the Tower middleware stack.
    ///
    /// When set, bindings and advanced Rust users can read this from the
    /// built [`ClientConfig`] to construct a
    /// [`BudgetLayer`](crate::tower::BudgetLayer).
    #[cfg(feature = "tower")]
    pub fn budget(mut self, config: BudgetConfig) -> Self {
        self.config.budget_config = Some(config);
        self
    }

    /// Add a single hook to the Tower hooks middleware stack.
    ///
    /// Hooks are invoked sequentially in registration order at request
    /// lifecycle points (pre-request, post-response, on-error).
    #[cfg(feature = "tower")]
    pub fn hook(mut self, hook: Arc<dyn LlmHook>) -> Self {
        self.config.hooks.push(hook);
        self
    }

    /// Set the full list of hooks for the Tower hooks middleware stack,
    /// replacing any previously registered hooks.
    ///
    /// Hooks are invoked sequentially in registration order.
    #[cfg(feature = "tower")]
    pub fn hooks(mut self, hooks: Vec<Arc<dyn LlmHook>>) -> Self {
        self.config.hooks = hooks;
        self
    }

    /// Set the cooldown duration after transient errors.
    ///
    /// When set, the client rejects requests with `ServiceUnavailable` for
    /// the given duration after a transient error (rate limit, timeout,
    /// server error).
    #[cfg(feature = "tower")]
    pub fn cooldown(mut self, duration: Duration) -> Self {
        self.config.cooldown_duration = Some(duration);
        self
    }

    /// Set per-model rate limiting configuration.
    ///
    /// When set, requests exceeding the configured RPM or TPM limits are
    /// rejected with [`LiterLlmError::RateLimited`](crate::error::LiterLlmError::RateLimited).
    #[cfg(feature = "tower")]
    pub fn rate_limit(mut self, config: RateLimitConfig) -> Self {
        self.config.rate_limit_config = Some(config);
        self
    }

    /// Set the global per-client in-flight provider request limit.
    #[cfg(feature = "tower")]
    pub fn in_flight_limit(mut self, config: InFlightLimitConfig) -> Self {
        self.config.in_flight_limit_config = Some(config);
        self
    }

    /// Set the background health check interval.
    ///
    /// When set, the client periodically probes the provider and rejects
    /// requests when the provider is unhealthy.
    #[cfg(feature = "tower")]
    pub fn health_check(mut self, interval: Duration) -> Self {
        self.config.health_check_interval = Some(interval);
        self
    }

    /// Enable or disable per-request cost tracking.
    ///
    /// When enabled, estimated USD cost is recorded on the current tracing
    /// span as `gen_ai.usage.cost`.
    #[cfg(feature = "tower")]
    pub fn cost_tracking(mut self, enabled: bool) -> Self {
        self.config.enable_cost_tracking = enabled;
        self
    }

    /// Enable or disable OpenTelemetry-compatible tracing spans.
    ///
    /// When enabled, every request is wrapped in a `gen_ai` tracing span
    /// with semantic convention attributes.
    #[cfg(feature = "tower")]
    pub fn tracing(mut self, enabled: bool) -> Self {
        self.config.enable_tracing = enabled;
        self
    }

    /// Set the HTTP transport configuration for connection pooling, DNS caching,
    /// and protocol selection.
    pub fn transport(mut self, config: TransportConfig) -> Self {
        self.config.transport = config;
        self
    }

    /// Send unary calls through `client` instead of the client the crate builds.
    ///
    /// The crate's TLS, proxy, redirect and DNS policy does not apply to a supplied client, so
    /// configure those on `client` yourself. URL validation still runs on every request.
    ///
    /// A supplied unary client also carries streaming calls unless
    /// [`http_stream_client`](Self::http_stream_client) supplies another one, so a single call
    /// covers both.
    ///
    /// Taking a `reqwest::Client` makes reqwest's major version part of this crate's public API:
    /// a major reqwest upgrade can require a change here.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.config.http_transport = Some(Arc::new(crate::http::transport::ReqwestTransport::new(client)));
        self
    }

    /// Send streaming calls through `client` instead of the client the crate builds.
    ///
    /// Streaming calls need a read timeout rather than a whole-request deadline, which is why
    /// the crate builds a second client; supply one here to keep that behavior with your own
    /// client. See [`http_client`](Self::http_client) for what a supplied client bypasses.
    #[cfg(any(feature = "native-http", feature = "wasm-http"))]
    pub fn http_stream_client(mut self, client: reqwest::Client) -> Self {
        self.config.http_stream_transport = Some(Arc::new(crate::http::transport::ReqwestTransport::new(client)));
        self
    }

    /// Send unary calls through a custom [`HttpTransport`].
    ///
    /// Use this for a transport that is not a `reqwest::Client`: a tower stack, an application's
    /// own HTTP client, or a test double that answers without a socket. The transport carries
    /// only the wire exchange; retries, response size limits and URL validation stay in the crate.
    ///
    /// The crate's no-redirect policy and its guarded DNS resolver belong to the client it
    /// builds, so they do not apply here: the transport must enforce any redirect or DNS limit
    /// itself. A non-empty [`blocked_networks`](Self::blocked_networks) needs that resolver, so
    /// setting one here is refused at construction.
    ///
    /// A supplied transport also carries streaming calls unless
    /// [`http_stream_transport`](Self::http_stream_transport) supplies another one.
    pub fn http_transport(mut self, transport: Arc<dyn HttpTransport>) -> Self {
        self.config.http_transport = Some(transport);
        self
    }

    /// Send streaming calls through a custom [`HttpTransport`].
    ///
    /// The crate's no-redirect policy and its guarded DNS resolver belong to the client it
    /// builds, so they do not apply here: the transport must enforce any redirect or DNS limit
    /// itself. A non-empty [`blocked_networks`](Self::blocked_networks) is refused at
    /// construction when a supplied transport would bypass it.
    pub fn http_stream_transport(mut self, transport: Arc<dyn HttpTransport>) -> Self {
        self.config.http_stream_transport = Some(transport);
        self
    }

    /// Replace the HTTP-level retry and back-off policy.
    pub fn http_retry_policy(mut self, policy: HttpRetryPolicy) -> Self {
        self.config.http_retry_policy = policy;
        self
    }

    /// Set the AWS region for the Bedrock provider (`bedrock/` model prefix).
    ///
    /// When unset, resolution falls back to `AWS_DEFAULT_REGION`, then
    /// `AWS_REGION`, then `us-east-1`.
    pub fn bedrock_region(mut self, region: impl Into<String>) -> Self {
        self.config.bedrock_region = Some(region.into());
        self
    }

    /// Set the cross-region inference profile prefix for Bedrock (e.g. `"us"`).
    ///
    /// When unset, falls back to the `BEDROCK_CROSS_REGION` environment variable.
    pub fn bedrock_cross_region_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.config.bedrock_cross_region_prefix = Some(prefix.into());
        self
    }

    /// Set explicit AWS credentials for Bedrock SigV4 signing, overriding
    /// `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN`.
    pub fn bedrock_credentials(
        mut self,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
    ) -> Self {
        self.config.bedrock_access_key_id = Some(access_key_id.into());
        self.config.bedrock_secret_access_key = Some(secret_access_key.into());
        self.config.bedrock_session_token = session_token;
        self
    }

    /// Consume the builder and return the completed [`ClientConfig`].
    #[must_use]
    pub fn build(self) -> ClientConfig {
        self.config
    }
}
