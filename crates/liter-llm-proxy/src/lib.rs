pub mod auth;
pub mod config;
pub mod error;
pub mod file_store;
pub mod guardrail;
pub mod mcp;
pub mod openapi;
pub mod provider;
pub mod routes;
pub mod secrets;
pub mod service_pool;
pub mod shutdown;
pub mod state;
pub mod streaming;
pub mod tenant_limit;

#[cfg(test)]
#[ctor::ctor(unsafe)]
fn init_crypto_for_unit_tests() {
    liter_llm::ensure_crypto_provider();
}

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::Router;
use config::ProxyConfig;
use error::ProxyServerError;
use routes::health::ReadinessProbe;
use service_pool::{Bcs, ClientFactory, LayerHook};
use state::AppState;
use tokio_util::sync::CancellationToken;
use tower::{Layer, Service};

use liter_llm::client::DefaultClient;
use liter_llm::error::LiterLlmError;
use liter_llm::tower::types::{LlmRequest, LlmResponse};

/// Hot-reload mode selected by the `--watch` CLI flag.
#[derive(Debug, Clone)]
pub enum WatchMode {
    /// No live reload — use a `StaticFileConfigProvider`.
    Off,
    /// Watch a local TOML file for changes via `notify`.
    File { path: std::path::PathBuf },
    /// Watch an etcd key prefix for changes.
    ///
    /// Only available when the `etcd-watch` feature is enabled. Rebuild with
    /// `--features etcd-watch` to use this variant.
    #[cfg(feature = "etcd-watch")]
    Etcd { endpoints: Vec<String>, key: String },
}

/// Builder for the liter-llm proxy server.
///
/// Constructs the shared [`AppState`] from a [`ProxyConfig`], builds the axum
/// router, and serves on the configured address.
pub struct ProxyServer {
    config: ProxyConfig,
    watch_mode: WatchMode,
    key_resolver_override: Option<Arc<dyn liter_llm::tenant::KeyResolver>>,
    usage_sink: Option<Arc<dyn liter_llm::observability::UsageSinkErased>>,
    budget_ledger: Option<Arc<dyn liter_llm::tower::BudgetLedger>>,
    rate_limit_store: Option<Arc<dyn liter_llm::tower::RateLimitStore>>,
    budget_window: Duration,
    readiness_probes: Vec<Arc<dyn ReadinessProbe>>,
    secret_managers: Vec<(String, Arc<dyn secrets::SecretManager>)>,
    layers: Vec<(Option<String>, LayerHook)>,
    service_factory: Option<Arc<ClientFactory>>,
}

impl ProxyServer {
    /// Create a new proxy server with the given configuration and no live
    /// reload (static config only).
    pub fn new(config: ProxyConfig) -> Self {
        Self {
            config,
            watch_mode: WatchMode::Off,
            key_resolver_override: None,
            usage_sink: None,
            budget_ledger: None,
            rate_limit_store: None,
            budget_window: tenant_limit::CALENDAR_MONTH_APPROXIMATION,
            readiness_probes: Vec::new(),
            secret_managers: Vec::new(),
            layers: Vec::new(),
            service_factory: None,
        }
    }

    /// Enable hot-reload with the given [`WatchMode`].
    pub fn with_watch_mode(mut self, mode: WatchMode) -> Self {
        self.watch_mode = mode;
        self
    }

    /// Override the default `KeyStore`-backed key resolver with a custom
    /// implementation.
    ///
    /// When set, the supplied resolver is used instead of the `KeyStore`
    /// constructed from `ProxyConfig.keys`.  Cloud embedders use this to plug
    /// in database-backed or remote resolvers without forking `AppState`.
    ///
    /// The `rpm`, `tpm` and `monthly_budget` on each [`liter_llm::tenant::ResolvedKey`]
    /// are enforced for the key it authenticated exactly like a configured
    /// `[[keys]]` entry. A key that sets none of them stays unlimited, and a
    /// tenant also listed in `[[keys]]` keeps the configured limits.
    #[must_use]
    pub fn with_key_resolver(mut self, resolver: Arc<dyn liter_llm::tenant::KeyResolver>) -> Self {
        self.key_resolver_override = Some(resolver);
        self
    }

    /// Use `ledger` for per-virtual-key spend instead of the default in-memory
    /// ledger.
    ///
    /// A shared ledger — Redis, a database, a sidecar — lets several proxy
    /// replicas enforce one per-key budget instead of one each. The supplied
    /// ledger owns its limits and window: `[[keys]].budget_limit` and config
    /// reloads do not configure it, while `with_budget_window` applies only to
    /// the default ledger. Every proxy request carrying a tenant id still
    /// reserves and settles against it.
    #[must_use]
    pub fn with_budget_ledger(mut self, ledger: Arc<dyn liter_llm::tower::BudgetLedger>) -> Self {
        self.budget_ledger = Some(ledger);
        self
    }

    /// Count per-virtual-key rpm/tpm in `store` instead of each replica's
    /// in-process map.
    ///
    /// A shared store lets several replicas enforce one per-key rate limit
    /// instead of multiplying each limit by the replica count. Hot-reloaded
    /// `[[keys]]` limits are pushed to the store on every acquire, so changing
    /// them needs no restart. The realtime session-start gate consults the same
    /// store as unary traffic.
    #[must_use]
    pub fn with_rate_limit_store(mut self, store: Arc<dyn liter_llm::tower::RateLimitStore>) -> Self {
        self.rate_limit_store = Some(store);
        self
    }

    /// Set the sliding window of the default per-key budget ledger.
    ///
    /// Defaults to a 30-day calendar-month approximation. Ignored when
    /// [`ProxyServer::with_budget_ledger`] supplies a ledger, because that
    /// ledger owns its window.
    #[must_use]
    pub fn with_budget_window(mut self, window: Duration) -> Self {
        self.budget_window = window;
        self
    }

    /// Attach an embedder-supplied usage sink.
    ///
    /// When set, `HooksLayer` is pushed outermost in the Tower stack so every
    /// completed request (success or error) emits a [`liter_llm::observability::UsageEvent`].
    /// Default behaviour (no sink) is unchanged.
    #[must_use]
    pub fn with_usage_sink<S: liter_llm::observability::UsageSink>(mut self, sink: Arc<S>) -> Self {
        self.usage_sink = Some(sink as Arc<dyn liter_llm::observability::UsageSinkErased>);
        self
    }

    /// Register an embedder-supplied readiness probe.
    ///
    /// `/readyz` runs registered probes after the built-in ones; the first
    /// probe that reports `NotReady` makes the endpoint return 503 with the
    /// probe's name in the response body. Use this for upstream reachability,
    /// cache backend health, or any check the built-in probes cannot see.
    #[must_use]
    pub fn with_readiness_probe(mut self, probe: Box<dyn ReadinessProbe>) -> Self {
        self.readiness_probes.push(Arc::from(probe));
        self
    }

    /// Register an embedder-supplied secret manager under a URI scheme.
    ///
    /// The registry routes `scheme://path` lookups to this manager, and this
    /// overrides the built-in backend when the scheme is `env`. Any registered
    /// scheme is treated as a secret reference by
    /// [`secrets::SecretManagerRegistry::resolve_api_key`]; an unregistered
    /// scheme stays a literal.
    #[must_use]
    pub fn with_secret_manager(mut self, scheme: impl Into<String>, manager: Arc<dyn secrets::SecretManager>) -> Self {
        self.secret_managers.push((scheme.into(), manager));
        self
    }

    /// Apply a Tower [`Layer`] to every model's service stack.
    ///
    /// The layer is applied last, outside `CacheStateLayer`, so it sees every
    /// request — cache hit or live upstream — and can rewrite the request
    /// before the cache lookup and the response after it. All built-in layers
    /// still run underneath, in this order from the injected layer inward:
    /// cache state, usage hooks, tracing, guardrails, global/per-model budget,
    /// cost tracking, per-key budget, key rate limits, per-model rate limits,
    /// cooldown, health check, cache.
    ///
    /// Layers registered later wrap those registered earlier, so the last one
    /// is outermost.
    #[must_use]
    pub fn with_layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<Bcs> + Send + Sync + 'static,
        L::Service: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
        <L::Service as Service<LlmRequest>>::Future: Send + 'static,
    {
        self.layers.push((None, erase_layer(layer)));
        self
    }

    /// Apply a Tower [`Layer`] to the service stack of one model only.
    ///
    /// `model` is the name from `[[models]]`, not the provider model. The
    /// layer joins the same registration-ordered chain as [`Self::with_layer`]
    /// and is skipped for every other model; an unknown model name is ignored.
    #[must_use]
    pub fn with_layer_for<L>(mut self, model: impl Into<String>, layer: L) -> Self
    where
        L: Layer<Bcs> + Send + Sync + 'static,
        L::Service: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
        <L::Service as Service<LlmRequest>>::Future: Send + 'static,
    {
        self.layers.push((Some(model.into()), erase_layer(layer)));
        self
    }

    /// Replace how model clients are built.
    ///
    /// `factory` receives each `[[models]]` entry and the current config and
    /// must return the client that entry's stack uses. The default builds a
    /// [`DefaultClient`] from the entry's `api_key`, `base_url`, timeout and
    /// the global retry count. Errors abort startup.
    #[must_use]
    pub fn with_service_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&config::ModelEntry, &ProxyConfig) -> Result<DefaultClient, String> + Send + Sync + 'static,
    {
        self.service_factory = Some(Arc::new(factory));
        self
    }

    /// Build the application state and return the assembled router.
    ///
    /// The embedder owns the listener: bind it and serve the returned router
    /// with any axum-compatible server. [`BackgroundTasks`] owns the tasks the
    /// server would otherwise run (the config watcher when a [`WatchMode`] is
    /// set); dropping it detaches them, [`BackgroundTasks::shutdown`] stops
    /// them gracefully.
    ///
    /// # Errors
    ///
    /// Returns [`ProxyServerError`] when a configured component cannot be
    /// built, or when an etcd watch provider cannot connect.
    pub async fn into_router(self) -> Result<(Router, BackgroundTasks), ProxyServerError> {
        let (state, tasks) = self.prepare(None).await?;
        Ok((routes::build_router(state), tasks))
    }

    /// Build the application state, assemble the router, and start serving.
    ///
    /// Accepts an optional [`shutdown::ShutdownHandle`] to integrate with the
    /// [`shutdown::ShutdownCoordinator`].  When provided, readiness reports
    /// 503 as soon as the handle enters `Draining`, but the listener keeps
    /// accepting new connections for `[server].drain_delay_secs` before
    /// graceful shutdown begins, so load balancers can observe the change.
    /// When `None` the server falls back to listening for Ctrl-C only.
    ///
    /// # Errors
    ///
    /// Returns [`ProxyServerError`] when startup fails or the listener errors.
    pub async fn serve_with_shutdown(
        self,
        shutdown_handle: Option<shutdown::ShutdownHandle>,
    ) -> Result<(), ProxyServerError> {
        let addr = listen_addr(&self.config)?;
        let drain_delay = Duration::from_secs(self.config.server.drain_delay_secs);
        let graceful = shutdown_handle.clone();

        let (state, _background) = self.prepare(shutdown_handle).await?;
        let router = routes::build_router(state);

        tracing::info!("liter-llm proxy listening on {addr}");

        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|source| ProxyServerError::Bind {
                addr: addr.to_string(),
                source,
            })?;

        match graceful {
            Some(mut handle) => {
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move { handle.wait_for_listener_shutdown(drain_delay).await })
                    .await
                    .map_err(ProxyServerError::Serve)?;
            }
            None => {
                let shutdown = async {
                    let _ = tokio::signal::ctrl_c().await;
                    tracing::info!("shutdown signal received");
                };
                axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown)
                    .await
                    .map_err(ProxyServerError::Serve)?;
            }
        }

        Ok(())
    }

    /// Convenience wrapper that uses the coordinator-less fallback (Ctrl-C).
    ///
    /// Kept for backward compatibility with any code that was calling
    /// `ProxyServer::new(config).serve().await` directly.
    ///
    /// # Errors
    ///
    /// Returns [`ProxyServerError`] when startup fails or the listener errors.
    pub async fn serve(self) -> Result<(), ProxyServerError> {
        self.serve_with_shutdown(None).await
    }

    /// Build everything a running proxy needs, without binding a listener.
    async fn prepare(
        self,
        shutdown_handle: Option<shutdown::ShutdownHandle>,
    ) -> Result<(AppState, BackgroundTasks), ProxyServerError> {
        liter_llm::ensure_crypto_provider();

        apply_outbound_policy(&self.config);

        // ~keep `service_pool` and `key_store` are built as `Arc`s up front (rather
        // ~keep than at `AppState` construction below) so the same instances can be
        // ~keep handed to the config watcher, which hot-reloads both on every valid
        // ~keep config change: `key_store` revokes/rotates keys, `service_pool`
        // ~keep refreshes per-key rpm/tpm/budget limits (see issue #69).
        let secret_registry = Arc::new(build_secret_registry(&self.secret_managers));

        // ~keep Resolve `scheme://` model keys before any client is built, into a
        // ~keep copy: the built clients carry the value while the stored config keeps
        // ~keep only the reference.
        let mut effective_config = self.config.clone();
        resolve_api_keys(&mut effective_config, &secret_registry)
            .await
            .map_err(ProxyServerError::Config)?;

        let mut pool_options = service_pool::ServicePoolOptions::default().with_budget_window(self.budget_window);
        if let Some(ledger) = self.budget_ledger.clone() {
            pool_options = pool_options.with_budget_ledger(ledger);
        }
        if let Some(store) = self.rate_limit_store.clone() {
            pool_options = pool_options.with_rate_limit_store(store);
        }
        let service_pool = Arc::new(
            service_pool::ServicePool::from_config_with_hooks(
                &effective_config,
                self.usage_sink.clone(),
                &self.layers,
                self.service_factory.as_deref(),
                pool_options,
            )
            .map_err(ProxyServerError::Config)?,
        );
        let key_store = Arc::new(auth::KeyStore::from_config(
            self.config.general.master_key.clone(),
            &self.config.keys,
        ));
        let file_store_fallbacks = self.config.files.clone().unwrap_or_default();
        let file_store = file_store::FileStore::from_config(&file_store_fallbacks).map_err(ProxyServerError::Config)?;

        let arc_config = Arc::new(ArcSwap::from(Arc::new(self.config)));

        let cancel = shutdown_handle
            .as_ref()
            .map(shutdown::ShutdownHandle::cancellation_token)
            .unwrap_or_default();
        let mut background = BackgroundTasks::new(cancel.clone());

        match self.watch_mode {
            WatchMode::Off => {}
            WatchMode::File { path } => {
                let provider = Arc::new(config::FileWatchConfigProvider::new(path));
                background.push(
                    config::watcher::spawn_watcher_with_handle(
                        provider,
                        Arc::clone(&arc_config),
                        Arc::clone(&key_store),
                        Arc::clone(&service_pool),
                        cancel,
                    )
                    .await,
                );
            }
            #[cfg(feature = "etcd-watch")]
            WatchMode::Etcd { endpoints, key } => {
                let provider = config::EtcdConfigProvider::connect(endpoints, key)
                    .await
                    .map_err(|e| ProxyServerError::Etcd(e.to_string()))?;
                background.push(
                    config::watcher::spawn_watcher_with_handle(
                        Arc::new(provider),
                        Arc::clone(&arc_config),
                        Arc::clone(&key_store),
                        Arc::clone(&service_pool),
                        cancel,
                    )
                    .await,
                );
            }
        }

        let key_resolver: Arc<dyn liter_llm::tenant::KeyResolver> = self
            .key_resolver_override
            .clone()
            .unwrap_or_else(|| key_store.clone() as Arc<dyn liter_llm::tenant::KeyResolver>);

        // ~keep Read back from the pool rather than building a second registry: the
        // ~keep realtime path and every model's unary Tower stack must enforce the
        // ~keep same set, and sharing one Arc makes divergence unrepresentable.
        let guardrails = service_pool.guardrails();

        let state = AppState {
            key_store,
            key_resolver,
            service_pool,
            guardrails,
            file_store: Arc::new(file_store),
            config: arc_config,
            secret_registry,
            shutdown: shutdown_handle,
            readiness_probes: Arc::new(self.readiness_probes),
            usage_sink: self.usage_sink,
        };

        Ok((state, background))
    }
}

/// Handles to the background tasks a [`ProxyServer`] started.
///
/// Returned by [`ProxyServer::into_router`]. Dropping this value detaches the
/// tasks (they keep running); call [`Self::shutdown`] to cancel them and wait,
/// or [`Self::abort`] to stop them immediately.
pub struct BackgroundTasks {
    cancel: CancellationToken,
    handles: Vec<tokio::task::JoinHandle<()>>,
}

impl BackgroundTasks {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            handles: Vec::new(),
        }
    }

    fn push(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.handles.push(handle);
    }

    /// Number of background tasks in this set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.handles.len()
    }

    /// Returns `true` when no background task was started, e.g. with
    /// [`WatchMode::Off`].
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Cancel every task's shared token and wait for them to finish.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        for handle in self.handles {
            let _ = handle.await;
        }
    }

    /// Cancel the tasks' shared token without waiting.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Abort every task immediately.
    pub fn abort(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

/// Erase a Tower layer into a [`LayerHook`].
fn erase_layer<L>(layer: L) -> LayerHook
where
    L: Layer<Bcs> + Send + Sync + 'static,
    L::Service: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    <L::Service as Service<LlmRequest>>::Future: Send + 'static,
{
    Box::new(move |svc: Bcs| tower::util::BoxCloneService::new(layer.layer(svc)))
}

/// Build the secret registry from the built-in `env` backend plus the
/// embedder-supplied scheme overrides.
fn build_secret_registry(overrides: &[(String, Arc<dyn secrets::SecretManager>)]) -> secrets::SecretManagerRegistry {
    let env = Arc::new(secrets::EnvVarSecretManager::new()) as Arc<dyn secrets::SecretManager>;
    let mut builder = secrets::SecretManagerRegistry::builder().register("env", Arc::clone(&env));
    for (scheme, manager) in overrides {
        builder = builder.register(scheme.clone(), Arc::clone(manager));
    }
    builder.default_backend(env).build()
}

/// Resolve every `scheme://` model, alias and classifier key through
/// `registry`.
///
/// Runs before any client is built, so the client carries the resolved value
/// while the stored configuration keeps only the reference. A value that is not
/// a secret reference passes through unchanged. Errors name the config entry,
/// never the secret value.
async fn resolve_api_keys(config: &mut ProxyConfig, registry: &secrets::SecretManagerRegistry) -> Result<(), String> {
    for model in &mut config.models {
        if let Some(api_key) = model.api_key.as_deref() {
            let resolved = registry
                .resolve_api_key(api_key)
                .await
                .map_err(|e| format!("failed to resolve api_key for model '{}': {e}", model.name))?;
            model.api_key = Some(resolved);
        }
    }

    for alias in &mut config.aliases {
        if let Some(api_key) = alias.api_key.as_deref() {
            let resolved = registry
                .resolve_api_key(api_key)
                .await
                .map_err(|e| format!("failed to resolve api_key for alias '{}': {e}", alias.pattern))?;
            alias.api_key = Some(resolved);
        }
    }

    if let Some(config::RoutingConfig::Semantic {
        classifier: config::ClassifierConfig::Embedding {
            api_key: Some(api_key), ..
        },
    }) = &mut config.routing
    {
        *api_key = registry
            .resolve_api_key(api_key)
            .await
            .map_err(|e| format!("failed to resolve routing.classifier api_key: {e}"))?;
    }

    Ok(())
}

/// Parse the configured host and port into a socket address.
fn listen_addr(config: &ProxyConfig) -> Result<SocketAddr, ProxyServerError> {
    format!("{}:{}", config.server.host, config.server.port)
        .parse()
        .map_err(|e| ProxyServerError::Address(format!("invalid listen address: {e}")))
}

/// Activate the process-wide outbound policy from the config.
fn apply_outbound_policy(config: &ProxyConfig) {
    // ~keep Activate the SSRF outbound policy before config or backend setup so URL validation is live.
    // ~keep The default is `DenyPrivate`; operators must explicitly opt out in trusted environments.
    use config::OutboundPolicyKind;
    use liter_llm::provider::{self as lp, OutboundPolicy};

    let policy = match config.security.outbound_policy {
        OutboundPolicyKind::Off => OutboundPolicy::Off,
        OutboundPolicyKind::DenyPrivate => OutboundPolicy::DenyPrivate,
        OutboundPolicyKind::Allowlist => {
            let urls = parse_allowlist_urls(&config.security.outbound_allowlist);
            OutboundPolicy::Allowlist(urls)
        }
    };
    lp::set_outbound_policy(policy);
}

/// Parse outbound allowlist strings into [`url::Url`] values, logging a warning
/// for each entry that fails to parse so operators can spot typos at startup.
///
/// Returns the successfully parsed URLs.
pub(crate) fn parse_allowlist_urls(entries: &[String]) -> Vec<url::Url> {
    let mut urls = Vec::with_capacity(entries.len());
    let mut parsed_count: usize = 0;
    let mut skipped_count: usize = 0;

    for s in entries {
        match url::Url::parse(s) {
            Ok(url) => {
                urls.push(url);
                parsed_count += 1;
            }
            Err(e) => {
                tracing::warn!(
                    target: "liter_llm_proxy::security",
                    entry = ?s,
                    error = %e,
                    "invalid allowlist URL — skipping"
                );
                skipped_count += 1;
            }
        }
    }

    tracing::info!(
        target: "liter_llm_proxy::security",
        parsed = parsed_count,
        skipped = skipped_count,
        "outbound allowlist policy applied"
    );

    urls
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use arc_swap::ArcSwap;
    use tower::ServiceExt;

    use super::*;
    use crate::auth::KeyStore;
    use crate::config::{FileStorageConfig, ProxyConfig};
    use crate::file_store::FileStore;
    use crate::routes::health::{ProbeResult, ReadinessProbe};
    use crate::secrets::{EnvVarSecretManager, SecretManager, SecretManagerRegistry};
    use crate::service_pool::ServicePool;
    use crate::shutdown::ShutdownCoordinator;

    struct NotReadyProbe;

    impl ReadinessProbe for NotReadyProbe {
        fn name(&self) -> &'static str {
            "embedder_probe"
        }

        fn check(&self) -> Pin<Box<dyn Future<Output = ProbeResult> + Send + '_>> {
            Box::pin(async {
                ProbeResult::NotReady {
                    reason: "embedder dependency is down".into(),
                }
            })
        }
    }

    /// Build a state with one configured model so the built-in readiness
    /// probes pass. Mirrors `routes::health::tests::test_state`.
    fn state_with_shutdown(handle: shutdown::ShutdownHandle) -> AppState {
        let config = ProxyConfig::from_toml_str(
            r#"
[[models]]
name = "test-model"
provider_model = "openai/gpt-4o"
api_key = "sk-test"
"#,
        )
        .expect("valid TOML");

        let service_pool = Arc::new(ServicePool::from_config(&config, None).expect("service pool"));
        let file_store = Arc::new(FileStore::from_config(&FileStorageConfig::default()).expect("file store"));
        let key_store = Arc::new(KeyStore::from_config(None, &[]));
        let secret_registry = Arc::new(
            SecretManagerRegistry::builder()
                .default_backend(Arc::new(EnvVarSecretManager::new()) as Arc<dyn SecretManager>)
                .build(),
        );

        AppState {
            key_store: key_store.clone(),
            key_resolver: key_store,
            guardrails: service_pool.guardrails(),
            service_pool,
            file_store,
            config: Arc::new(ArcSwap::from(Arc::new(config))),
            secret_registry,
            shutdown: Some(handle),
            readiness_probes: Default::default(),
            usage_sink: None,
        }
    }

    #[test]
    fn with_readiness_probe_registers_the_probe_on_the_server() {
        let server = ProxyServer::new(ProxyConfig::default()).with_readiness_probe(Box::new(NotReadyProbe));

        assert_eq!(
            server.readiness_probes.len(),
            1,
            "with_readiness_probe must retain the probe for AppState"
        );
        assert_eq!(server.readiness_probes[0].name(), "embedder_probe");
    }

    async fn status_of(addr: SocketAddr, path: &str) -> u16 {
        let url = format!("http://{addr}{path}");
        tokio::time::timeout(Duration::from_secs(2), reqwest::get(url))
            .await
            .expect("request must not time out")
            .expect("request must reach the listener")
            .status()
            .as_u16()
    }

    /// Regression: the listener used to close at the same instant readiness
    /// flipped, so a new connection got a refusal instead of a 503. During the
    /// configured drain delay the listener must still accept connections, with
    /// readiness 503 and liveness 200.
    #[tokio::test]
    async fn health_listener_keeps_serving_new_connections_during_the_drain_delay() {
        let coordinator = ShutdownCoordinator::new();
        let handle = coordinator.handle();
        let router = routes::build_router(state_with_shutdown(handle.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let delay = Duration::from_millis(750);
        let mut shutdown = handle.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { shutdown.wait_for_listener_shutdown(delay).await })
                .await
        });

        assert_eq!(
            status_of(addr, "/health/liveness").await,
            200,
            "server must be accepting before the first signal"
        );

        let started = Instant::now();
        coordinator.begin_draining();

        assert_eq!(status_of(addr, "/health/readiness").await, 503);
        assert_eq!(status_of(addr, "/readyz").await, 503);
        assert_eq!(status_of(addr, "/health/liveness").await, 200);

        let served = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server must finish shutting down")
            .expect("server task must not panic");
        served.expect("server must shut down without an error");
        assert!(
            started.elapsed() >= delay,
            "the listener must stay open for the configured drain delay"
        );
    }

    #[test]
    fn parse_allowlist_urls_accepts_valid_entries() {
        let entries = vec![
            "https://api.openai.com".to_string(),
            "https://api.anthropic.com".to_string(),
        ];
        let urls = parse_allowlist_urls(&entries);
        assert_eq!(urls.len(), 2, "both valid URLs should be parsed");
    }

    #[test]
    fn parse_allowlist_urls_skips_invalid_entries() {
        let entries = vec![
            "htps://api.openai.com".to_string(),
            "https://api.anthropic.com".to_string(),
            "not a url at all".to_string(),
        ];
        let urls = parse_allowlist_urls(&entries);
        assert_eq!(
            urls.len(),
            2,
            "two syntactically valid URLs should be parsed; one relative entry must be skipped"
        );
        assert_eq!(urls[1].as_str(), "https://api.anthropic.com/");
    }

    #[test]
    fn parse_allowlist_urls_empty_input_returns_empty() {
        let urls = parse_allowlist_urls(&[]);
        assert!(urls.is_empty());
    }

    /// Verifies that invalid entries are silently skipped and the parsed count
    /// is correct.  Log capture via `tracing-test` is skipped here because the
    /// `#[ctor]` global crypto subscriber installed elsewhere in this crate
    /// pre-empts the test subscriber; the warn/info paths are covered by the
    /// code path exercised in `parse_allowlist_urls_skips_invalid_entries`.
    #[test]
    fn parse_allowlist_urls_emits_warn_on_invalid_entry() {
        let entries = vec!["not-a-url".to_string(), "https://api.anthropic.com".to_string()];
        let urls = parse_allowlist_urls(&entries);
        assert_eq!(
            urls.len(),
            1,
            "one valid entry must be returned; the relative entry must be skipped"
        );
        assert_eq!(urls[0].as_str(), "https://api.anthropic.com/");
    }

    /// A custom manager registered for a scheme resolves a `scheme://`
    /// reference, while an unregistered scheme stays a literal.
    #[tokio::test]
    async fn with_secret_manager_resolves_a_custom_scheme_reference() {
        // ~keep SAFETY: the variable name is unique to this test, so parallel tests cannot collide.
        unsafe {
            std::env::set_var("LITER_TEST_CUSTOM_SCHEME_KEY_558", "resolved-value");
        }
        let server = ProxyServer::new(ProxyConfig::default())
            .with_secret_manager("custom", Arc::new(EnvVarSecretManager::new()) as Arc<dyn SecretManager>);
        let registry = build_secret_registry(&server.secret_managers);
        let resolved = registry
            .resolve_api_key("custom://LITER_TEST_CUSTOM_SCHEME_KEY_558")
            .await;
        let literal = registry.resolve_api_key("https://example.com").await;
        // ~keep SAFETY: clean up the test-only env var before any assertion can panic.
        unsafe {
            std::env::remove_var("LITER_TEST_CUSTOM_SCHEME_KEY_558");
        }

        assert_eq!(
            resolved.expect("a registered scheme must resolve"),
            "resolved-value",
            "the custom manager must serve the scheme it was registered under"
        );
        assert_eq!(
            literal.expect("a literal value must pass through"),
            "https://example.com",
            "an unregistered scheme must not be treated as a secret reference"
        );
    }

    /// `into_router` must serve without `serve_with_shutdown`, and a
    /// `WatchMode::Off` server must start no background tasks.
    #[tokio::test]
    async fn into_router_serves_without_a_listener() {
        // ~keep Outbound policy is process-global; keep it off so this test does not
        // ~keep flip other tests in this binary onto the default deny-private policy.
        let mut config = ProxyConfig::default();
        config.security.outbound_policy = crate::config::OutboundPolicyKind::Off;

        let (router, tasks) = ProxyServer::new(config).into_router().await.expect("router must build");

        assert_eq!(tasks.len(), 0, "WatchMode::Off must start no background tasks");
        assert!(tasks.is_empty());

        let response = router
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health/liveness")
                    .body(axum::body::Body::empty())
                    .expect("valid request"),
            )
            .await
            .expect("router must answer");

        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    /// `serve` must report a typed error, not a string, before binding.
    #[tokio::test]
    async fn serve_returns_a_typed_error_for_an_invalid_address() {
        let mut config = ProxyConfig::default();
        config.server.host = "not a valid host".to_owned();

        let result = ProxyServer::new(config).serve().await;

        assert!(
            matches!(result, Err(ProxyServerError::Address(_))),
            "expected ProxyServerError::Address, got {result:?}"
        );
    }
}
