//! A managed LLM client that optionally routes requests through a Tower
//! middleware stack (cache, budget, hooks, cooldown, rate limiting, health
//! checks, cost tracking, tracing) when the corresponding [`ClientConfig`]
//! fields are set.
//!
//! When no middleware is configured the client delegates directly to the
//! underlying [`DefaultClient`], adding zero overhead.  When middleware *is*
//! configured, each [`LlmClient`] method converts its typed request into an
//! [`LlmRequest`], sends it through a cloned Tower service stack, and extracts
//! the typed response from the resulting [`LlmResponse`].
//!
//! # Tower `Service::call` takes `&mut self`
//!
//! The [`LlmClient`] trait requires `&self` receivers but Tower's
//! `Service::call` takes `&mut self`.  All our middleware services are `Clone`
//! (state is behind `Arc`) so we clone the service per call — this is a cheap
//! series of `Arc` reference-count bumps.
//!
//! The stack is stored as a
//! [`BoxCloneSyncService`](tower::util::BoxCloneSyncService), whose inner trait
//! object is `Send + Sync`, so cloning it needs no lock and [`ManagedClient`]
//! stays `Sync` (as [`LlmClient`] requires).
//!
//! # Composing the stack yourself
//!
//! [`ManagedClient::from_parts`] wraps any caller-composed
//! `Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError>` in the
//! typed [`LlmClient`] surface, so an application can supply its own layers or
//! reorder the standard ones instead of accepting the default order that
//! [`ManagedClient::new`] builds from [`ClientConfig`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tower::util::BoxCloneSyncService;
use tower::{Layer, Service};

use super::config::ClientConfig;
use super::{BatchClient, BoxFuture, BoxStream, CallOptions, DefaultClient, FileClient, LlmClient, ResponseClient};
use crate::error::{LiterLlmError, Result};
#[cfg(feature = "opendal-cache")]
use crate::tower::OpenDalCacheStore;
use crate::tower::types::{LlmRequest, LlmResponse};
use crate::tower::{
    BudgetLayer, BudgetState, CacheBackend, CacheLayer, CacheStateLayer, CooldownLayer, CostTrackingLayer,
    HealthCheckLayer, HooksLayer, InFlightLimitLayer, LlmService, ModelRateLimitLayer, TracingLayer,
};
use crate::types::audio::{CreateSpeechRequest, CreateTranscriptionRequest, TranscriptionResponse};
use crate::types::batch::{BatchListQuery, BatchListResponse, BatchObject, CreateBatchRequest};
use crate::types::files::{CreateFileRequest, DeleteResponse, FileListQuery, FileListResponse, FileObject};
use crate::types::image::{CreateImageRequest, ImagesResponse};
use crate::types::moderation::{ModerationRequest, ModerationResponse};
use crate::types::ocr::{OcrRequest, OcrResponse};
use crate::types::rerank::{RerankRequest, RerankResponse};
use crate::types::responses::{CreateResponseRequest, ResponseObject, ResponseStreamEvent};
use crate::types::search::{SearchRequest, SearchResponse};
use crate::types::{
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, EmbeddingRequest, EmbeddingResponse,
    ModelsListResponse,
};

/// The boxed Tower stack that inference calls are routed through.
///
/// Its inner trait object is `Send + Sync`, so cloning the stack per call
/// takes no lock and `ManagedClient` stays `Sync`.
type ManagedStack = BoxCloneSyncService<LlmRequest, LlmResponse, LiterLlmError>;

/// A managed LLM client that wraps [`DefaultClient`] with optional Tower
/// middleware (cache, cooldown, rate limiting, health checks, cost tracking,
/// budget, hooks, tracing).
///
/// Construct via [`ManagedClient::new`].  If the provided [`ClientConfig`]
/// contains any middleware configuration the corresponding Tower layers are
/// composed into a service stack.  Otherwise requests pass straight through
/// to the inner [`DefaultClient`].
///
/// To supply your own layer instances, or to choose the order, compose the
/// stack with [`tower::ServiceBuilder`] over [`LlmService`] and wrap it with
/// [`ManagedClient::from_parts`].
///
/// `ManagedClient` implements [`LlmClient`] and can be used everywhere a
/// `DefaultClient` is expected.
///
/// # Calls that bypass the middleware stack
///
/// Three method families go straight to the inner [`DefaultClient`] and never
/// pass through the Tower layers:
///
/// - **Files** ([`FileClient`]) and **batches** ([`BatchClient`]) are
///   administrative operations: they move bytes and jobs around but generate no
///   model output, so budget, rate limit, cache, guardrail, hook, cost and
///   tracing layers have nothing to enforce.
/// - **Responses** ([`ResponseClient`], `create_response` and
///   `create_response_stream`) do generate and bill model output, but
///   [`LlmRequestKind`](crate::tower::types::LlmRequestKind) has no Responses
///   variant, so the stack cannot carry the request (see #519). This is
///   interim: the first Responses call on a client with middleware configured
///   logs one `tracing::warn!`. `retrieve_response` and `cancel_response` are
///   administrative, like files and batches.
#[cfg_attr(alef, alef(skip))]
pub struct ManagedClient {
    /// The raw client — used directly when no middleware is configured, and
    /// also wrapped by the Tower service when middleware *is* configured.
    inner: Arc<DefaultClient>,

    /// When `Some`, requests are routed through this Tower service stack
    /// instead of going directly to `inner`.
    service: Option<ManagedStack>,

    /// Budget state handle, exposed so callers can query accumulated spend.
    /// `None` when no budget middleware is configured.
    budget_state: Option<Arc<BudgetState>>,

    /// Set once the interim Responses-bypass warning has been emitted, so a
    /// client warns once instead of on every call.
    responses_bypass_warned: AtomicBool,
}

// ~keep SAFETY: `Arc<DefaultClient>` and `Arc<BudgetState>` are both `Send + Sync`,
// ~keep and `ManagedStack` keeps its trait object `Send + Sync`.

impl ManagedClient {
    /// Build a managed client.
    ///
    /// `model_hint` guides provider auto-detection — see
    /// [`DefaultClient::new`] for details.
    ///
    /// If the config contains any middleware settings (cache, budget, hooks,
    /// cooldown, rate limit, health check, cost tracking, tracing) the
    /// corresponding Tower layers are composed into a service stack.
    /// Otherwise requests pass straight through to the inner client.
    ///
    /// # Default stack order
    ///
    /// When enabled, the layers wrap the base [`LlmService`] in this order
    /// (innermost first): in-flight limit, cache, health check, cooldown,
    /// per-model rate limit, cost tracking, budget, hooks, tracing, and the
    /// cache-state scope outermost. To choose your own layers or order, build
    /// the stack with [`tower::ServiceBuilder`] and use
    /// [`ManagedClient::from_parts`].
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying [`DefaultClient`] cannot be
    /// constructed (e.g. invalid headers or HTTP client build failure).
    pub fn new(config: ClientConfig, model_hint: Option<&str>) -> Result<Self> {
        let client = DefaultClient::new(config.clone(), model_hint)?;
        Self::from_client(client, &config)
    }

    /// Wrap an already-composed Tower `stack` so its layers serve the typed
    /// [`LlmClient`] methods.
    ///
    /// `stack` is any service whose request, response and error types sit on
    /// the Tower boundary, so its layers can be arbitrary and in any order:
    ///
    /// ```rust,ignore
    /// let stack = ServiceBuilder::new()
    ///     .layer(my_logging_layer)
    ///     .layer(CacheLayer::new(cache_cfg))
    ///     .service(LlmService::new(client.clone()));
    /// let client = ManagedClient::from_parts(client, stack);
    /// ```
    ///
    /// `client` is the [`DefaultClient`] the stack delegates its inference
    /// calls to. It also serves the calls that never enter the stack — files,
    /// batches and responses (see [`ManagedClient`]).
    ///
    /// Unlike [`ManagedClient::new`], this reads no middleware options from
    /// [`ClientConfig`] and cannot see a budget layer's state, so
    /// [`ManagedClient::budget_state`] returns `None`; keep your own handle to
    /// the state you gave the layer.
    pub fn from_parts<S>(client: DefaultClient, stack: S) -> Self
    where
        S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + Sync + 'static,
        S::Future: Send + 'static,
    {
        Self {
            inner: Arc::new(client),
            service: Some(BoxCloneSyncService::new(stack)),
            budget_state: None,
            responses_bypass_warned: AtomicBool::new(false),
        }
    }

    /// Wrap an already-built `client` with the middleware described by `config`.
    pub(crate) fn from_client(client: DefaultClient, config: &ClientConfig) -> Result<Self> {
        let inner = Arc::new(client);

        let (service, budget_state) = build_service_stack(config, Arc::clone(&inner))?;

        Ok(Self {
            inner,
            service,
            budget_state,
            responses_bypass_warned: AtomicBool::new(false),
        })
    }

    /// Return a reference to the underlying [`DefaultClient`].
    #[must_use]
    pub fn inner(&self) -> &DefaultClient {
        &self.inner
    }

    /// Return the budget state handle, if budget middleware is configured.
    ///
    /// Use this to query accumulated spend at runtime.
    #[must_use]
    pub fn budget_state(&self) -> Option<&Arc<BudgetState>> {
        self.budget_state.as_ref()
    }

    /// Return `true` when middleware is active (requests go through the Tower
    /// service stack).
    #[must_use]
    pub fn has_middleware(&self) -> bool {
        self.service.is_some()
    }

    /// Clone the Tower service and call it with `req`, returning the raw
    /// [`LlmResponse`].
    fn call_service(&self, req: LlmRequest) -> BoxFuture<'static, Result<LlmResponse>> {
        let mut svc = match self.service.as_ref() {
            Some(svc) => svc.clone(),
            None => {
                return Box::pin(async {
                    Err(LiterLlmError::InternalError {
                        message: "call_service called without middleware stack".into(),
                    })
                });
            }
        };
        Box::pin(async move { svc.call(req).await })
    }

    /// Emit the interim Responses-bypass warning once per client.
    ///
    /// Only warns when middleware is configured; with no stack there is nothing
    /// being bypassed.
    fn warn_responses_bypass(&self) {
        if self.service.is_none() || self.responses_bypass_warned.swap(true, Ordering::Relaxed) {
            return;
        }
        // ~keep The stack cannot carry a Responses call until #519 adds the variants,
        // ~keep so name the endpoint and the layers that do not apply.
        tracing::warn!(
            endpoint = "/v1/responses",
            "the Responses endpoint (/v1/responses) is not covered by the middleware stack: \
             create_response and create_response_stream go straight to the provider because the stack has \
             no Responses request kind yet (see #519), so budget, rate limit, cache, guardrails, hooks, \
             cost tracking and tracing do not apply to these calls"
        );
    }
}

/// Inspect the config and, when at least one middleware option is set,
/// compose a Tower service stack wrapping the given client.
///
/// Returns `(Some(service), budget_state)` when middleware is configured,
/// or `(None, None)` when the config has no middleware.
fn build_service_stack(
    config: &ClientConfig,
    client: Arc<DefaultClient>,
) -> Result<(Option<ManagedStack>, Option<Arc<BudgetState>>)> {
    let has_cache = config.cache_config.is_some();
    let has_budget = config.budget_config.is_some();
    let has_hooks = !config.hooks.is_empty();
    let has_cooldown = config.cooldown_duration.is_some();
    let has_rate_limit = config.rate_limit_config.is_some();
    let has_in_flight_limit = config.in_flight_limit_config.is_some();
    let has_health_check = config.health_check_interval.is_some();
    let has_cost = config.enable_cost_tracking;
    let has_tracing = config.enable_tracing;

    if !has_cache
        && !has_budget
        && !has_hooks
        && !has_cooldown
        && !has_rate_limit
        && !has_in_flight_limit
        && !has_health_check
        && !has_cost
        && !has_tracing
    {
        return Ok((None, None));
    }

    let base = LlmService::new_from_arc(client);

    let mut budget_state: Option<Arc<BudgetState>> = None;

    let svc: ManagedStack = BoxCloneSyncService::new(base);

    let svc = if let Some(ref in_flight_cfg) = config.in_flight_limit_config {
        let layer = InFlightLimitLayer::new(in_flight_cfg.clone())?;
        BoxCloneSyncService::new(layer.layer(svc))
    } else {
        svc
    };

    let svc = if let Some(ref cache_cfg) = config.cache_config {
        let layer = if let Some(ref store) = config.cache_store {
            CacheLayer::with_store_and_config(Arc::clone(store), cache_cfg)
        } else {
            match &cache_cfg.backend {
                CacheBackend::Memory => CacheLayer::new(cache_cfg.clone()),
                #[cfg(feature = "opendal-cache")]
                CacheBackend::OpenDal {
                    scheme,
                    config: backend_config,
                } => {
                    match OpenDalCacheStore::from_config(scheme, backend_config.clone(), "llm-cache/", cache_cfg.ttl) {
                        Ok(store) => CacheLayer::with_store_and_config(Arc::new(store), cache_cfg),
                        Err(e) => {
                            tracing::warn!("Failed to create OpenDAL cache store, falling back to in-memory: {e}");
                            CacheLayer::new(cache_cfg.clone())
                        }
                    }
                }
            }
        };
        BoxCloneSyncService::new(layer.layer(svc))
    } else {
        svc
    };

    let svc = if let Some(interval) = config.health_check_interval {
        let layer = HealthCheckLayer::new(interval);
        BoxCloneSyncService::new(layer.layer(svc))
    } else {
        svc
    };

    let svc = if let Some(duration) = config.cooldown_duration {
        let layer = CooldownLayer::new(duration);
        BoxCloneSyncService::new(layer.layer(svc))
    } else {
        svc
    };

    let svc = if let Some(ref rl_cfg) = config.rate_limit_config {
        let layer = ModelRateLimitLayer::new(rl_cfg.clone());
        BoxCloneSyncService::new(layer.layer(svc))
    } else {
        svc
    };

    let svc = if has_cost {
        match config.pricing.clone() {
            Some(pricing) => BoxCloneSyncService::new(CostTrackingLayer::with_pricing_source(pricing).layer(svc)),
            None => BoxCloneSyncService::new(CostTrackingLayer.layer(svc)),
        }
    } else {
        svc
    };

    let svc = if let Some(ref budget_cfg) = config.budget_config {
        let state = Arc::new(BudgetState::new());
        budget_state = Some(Arc::clone(&state));
        let layer = match config.pricing.clone() {
            Some(pricing) => BudgetLayer::with_pricing_source(budget_cfg.clone(), state, pricing),
            None => BudgetLayer::new(budget_cfg.clone(), state),
        };
        BoxCloneSyncService::new(layer.layer(svc))
    } else {
        svc
    };

    let svc = if has_hooks {
        let layer = HooksLayer::new(config.hooks.clone());
        BoxCloneSyncService::new(layer.layer(svc))
    } else {
        svc
    };

    let svc = if has_tracing {
        BoxCloneSyncService::new(TracingLayer.layer(svc))
    } else {
        svc
    };

    // ~keep Outermost so a cache hit is visible to every charging layer. The core
    // ~keep budget, rate-limit and cost layers also scope the cell themselves when
    // ~keep no outer scope exists; this keeps a single cell for the whole stack.
    let svc = if config.cache_config.is_some() {
        BoxCloneSyncService::new(CacheStateLayer.layer(svc))
    } else {
        svc
    };

    Ok((Some(svc), budget_state))
}

impl LlmClient for ManagedClient {
    fn chat(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
        self.chat_with(req, CallOptions::new())
    }

    fn chat_with(
        &self,
        req: ChatCompletionRequest,
        options: CallOptions,
    ) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
        if self.service.is_none() {
            return self.inner.chat_with(req, options);
        }
        let fut = self.call_service(LlmRequest::Chat(req).with_options(options));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Chat(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Chat response, got {other:?}"),
                }),
            }
        })
    }

    fn chat_stream(
        &self,
        req: ChatCompletionRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
        self.chat_stream_with(req, CallOptions::new())
    }

    fn chat_stream_with(
        &self,
        req: ChatCompletionRequest,
        options: CallOptions,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
        if self.service.is_none() {
            return self.inner.chat_stream_with(req, options);
        }
        let fut = self.call_service(LlmRequest::ChatStream(req).with_options(options));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::ChatStream(s) => Ok(s),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected ChatStream response, got {other:?}"),
                }),
            }
        })
    }

    fn embed(&self, req: EmbeddingRequest) -> BoxFuture<'_, Result<EmbeddingResponse>> {
        self.embed_with(req, CallOptions::new())
    }

    fn embed_with(&self, req: EmbeddingRequest, options: CallOptions) -> BoxFuture<'_, Result<EmbeddingResponse>> {
        if self.service.is_none() {
            return self.inner.embed_with(req, options);
        }
        let fut = self.call_service(LlmRequest::Embed(req).with_options(options));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Embed(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Embed response, got {other:?}"),
                }),
            }
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<ModelsListResponse>> {
        if self.service.is_none() {
            return self.inner.list_models();
        }
        let fut = self.call_service(LlmRequest::ListModels());
        Box::pin(async move {
            match fut.await? {
                LlmResponse::ListModels(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected ListModels response, got {other:?}"),
                }),
            }
        })
    }

    fn image_generate(&self, req: CreateImageRequest) -> BoxFuture<'_, Result<ImagesResponse>> {
        if self.service.is_none() {
            return self.inner.image_generate(req);
        }
        let fut = self.call_service(LlmRequest::ImageGenerate(req));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::ImageGenerate(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected ImageGenerate response, got {other:?}"),
                }),
            }
        })
    }

    fn speech(&self, req: CreateSpeechRequest) -> BoxFuture<'_, Result<bytes::Bytes>> {
        if self.service.is_none() {
            return self.inner.speech(req);
        }
        let fut = self.call_service(LlmRequest::Speech(req));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Speech(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Speech response, got {other:?}"),
                }),
            }
        })
    }

    fn transcribe(&self, req: CreateTranscriptionRequest) -> BoxFuture<'_, Result<TranscriptionResponse>> {
        if self.service.is_none() {
            return self.inner.transcribe(req);
        }
        let fut = self.call_service(LlmRequest::Transcribe(req));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Transcribe(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Transcribe response, got {other:?}"),
                }),
            }
        })
    }

    fn moderate(&self, req: ModerationRequest) -> BoxFuture<'_, Result<ModerationResponse>> {
        if self.service.is_none() {
            return self.inner.moderate(req);
        }
        let fut = self.call_service(LlmRequest::Moderate(req));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Moderate(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Moderate response, got {other:?}"),
                }),
            }
        })
    }

    fn rerank(&self, req: RerankRequest) -> BoxFuture<'_, Result<RerankResponse>> {
        if self.service.is_none() {
            return self.inner.rerank(req);
        }
        let fut = self.call_service(LlmRequest::Rerank(req));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Rerank(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Rerank response, got {other:?}"),
                }),
            }
        })
    }

    fn search(&self, req: SearchRequest) -> BoxFuture<'_, Result<SearchResponse>> {
        if self.service.is_none() {
            return self.inner.search(req);
        }
        let fut = self.call_service(LlmRequest::Search(req));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Search(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Search response, got {other:?}"),
                }),
            }
        })
    }

    fn ocr(&self, req: OcrRequest) -> BoxFuture<'_, Result<OcrResponse>> {
        if self.service.is_none() {
            return self.inner.ocr(req);
        }
        let fut = self.call_service(LlmRequest::Ocr(req));
        Box::pin(async move {
            match fut.await? {
                LlmResponse::Ocr(r) => Ok(r),
                other => Err(LiterLlmError::InternalError {
                    message: format!("expected Ocr response, got {other:?}"),
                }),
            }
        })
    }
}

/// File operations bypass the Tower stack: they are administrative and
/// generate no model output. See [`ManagedClient`] for all bypassing calls.
impl FileClient for ManagedClient {
    fn create_file(&self, req: CreateFileRequest) -> BoxFuture<'_, Result<FileObject>> {
        self.inner.create_file(req)
    }

    fn retrieve_file(&self, file_id: &str) -> BoxFuture<'_, Result<FileObject>> {
        self.inner.retrieve_file(file_id)
    }

    fn delete_file(&self, file_id: &str) -> BoxFuture<'_, Result<DeleteResponse>> {
        self.inner.delete_file(file_id)
    }

    fn list_files(&self, query: Option<FileListQuery>) -> BoxFuture<'_, Result<FileListResponse>> {
        self.inner.list_files(query)
    }

    fn file_content(&self, file_id: &str) -> BoxFuture<'_, Result<bytes::Bytes>> {
        self.inner.file_content(file_id)
    }
}

/// Batch operations bypass the Tower stack: they are administrative and
/// generate no model output. See [`ManagedClient`] for all bypassing calls.
impl BatchClient for ManagedClient {
    fn create_batch(&self, req: CreateBatchRequest) -> BoxFuture<'_, Result<BatchObject>> {
        self.inner.create_batch(req)
    }

    fn retrieve_batch(&self, batch_id: &str) -> BoxFuture<'_, Result<BatchObject>> {
        self.inner.retrieve_batch(batch_id)
    }

    fn list_batches(&self, query: Option<BatchListQuery>) -> BoxFuture<'_, Result<BatchListResponse>> {
        self.inner.list_batches(query)
    }

    fn cancel_batch(&self, batch_id: &str) -> BoxFuture<'_, Result<BatchObject>> {
        self.inner.cancel_batch(batch_id)
    }
}

/// Responses calls bypass the Tower stack: they generate model output, but the
/// stack has no Responses request kind until #519, so the client warns once on
/// the first bypass. See [`ManagedClient`] for all bypassing calls.
impl ResponseClient for ManagedClient {
    fn create_response(&self, req: CreateResponseRequest) -> BoxFuture<'_, Result<ResponseObject>> {
        self.warn_responses_bypass();
        self.inner.create_response(req)
    }

    fn create_response_stream(
        &self,
        req: CreateResponseRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ResponseStreamEvent>>>> {
        self.warn_responses_bypass();
        self.inner.create_response_stream(req)
    }

    fn retrieve_response(&self, response_id: &str) -> BoxFuture<'_, Result<ResponseObject>> {
        self.inner.retrieve_response(response_id)
    }

    fn cancel_response(&self, response_id: &str) -> BoxFuture<'_, Result<ResponseObject>> {
        self.inner.cancel_response(response_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::client::ClientConfigBuilder;

    /// Collects the messages of the warnings that a closure logs.
    struct WarningLog(Arc<Mutex<Vec<String>>>);

    impl tracing::field::Visit for WarningLog {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        }
    }

    struct WarningSubscriber(Arc<Mutex<Vec<String>>>);

    impl tracing::Subscriber for WarningSubscriber {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                event.record(&mut WarningLog(Arc::clone(&self.0)));
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn response_request() -> CreateResponseRequest {
        CreateResponseRequest {
            model: "gpt-5".into(),
            ..Default::default()
        }
    }

    /// Verify the interim Responses warning fires once per client, not per
    /// call, and names the bypassed endpoint.
    #[test]
    fn responses_bypass_warns_once_per_client() {
        use crate::tower::BudgetConfig;

        let config = ClientConfigBuilder::new("test-key")
            .budget(BudgetConfig::default())
            .build();
        let client = ManagedClient::new(config, None).expect("should build");

        let warnings = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(WarningSubscriber(Arc::clone(&warnings)), || {
            drop(client.create_response(response_request()));
            drop(client.create_response(response_request()));
            drop(client.create_response_stream(response_request()));
        });

        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "expected one warning per client, got {warnings:?}");
        assert!(warnings[0].contains("/v1/responses"), "{warnings:?}");
    }

    /// Verify a client without middleware warns nothing, since nothing is
    /// bypassed.
    #[test]
    fn responses_bypass_is_silent_without_middleware() {
        let client = ManagedClient::new(ClientConfig::new("test-key"), None).expect("should build");

        let warnings = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(WarningSubscriber(Arc::clone(&warnings)), || {
            drop(client.create_response(response_request()));
            drop(client.create_response_stream(response_request()));
        });

        let warnings = warnings.lock().unwrap();
        assert!(
            warnings.is_empty(),
            "expected no warning without middleware, got {warnings:?}"
        );
    }

    /// Verify that `ManagedClient` with no middleware config has no service
    /// stack and `has_middleware()` returns false.
    #[test]
    fn no_middleware_when_config_is_plain() {
        let config = ClientConfig::new("test-key");
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(!client.has_middleware());
        assert!(client.budget_state().is_none());
    }

    /// Verify that adding a cache config activates middleware.
    #[test]
    fn middleware_active_with_cache_config() {
        use crate::tower::CacheConfig;
        let config = ClientConfigBuilder::new("test-key")
            .cache(CacheConfig::default())
            .build();
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(client.has_middleware());
    }

    /// Verify that adding a budget config activates middleware and exposes
    /// budget state.
    #[test]
    fn middleware_active_with_budget_config() {
        use crate::tower::BudgetConfig;
        let config = ClientConfigBuilder::new("test-key")
            .budget(BudgetConfig::default())
            .build();
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(client.has_middleware());
        assert!(client.budget_state().is_some());
    }

    /// Verify that cooldown configuration activates middleware.
    #[test]
    fn middleware_active_with_cooldown() {
        use std::time::Duration;
        let config = ClientConfigBuilder::new("test-key")
            .cooldown(Duration::from_secs(30))
            .build();
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(client.has_middleware());
    }

    /// Verify that tracing configuration activates middleware.
    #[test]
    fn middleware_active_with_tracing() {
        let config = ClientConfigBuilder::new("test-key").tracing(true).build();
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(client.has_middleware());
    }

    /// Verify that cost tracking configuration activates middleware.
    #[test]
    fn middleware_active_with_cost_tracking() {
        let config = ClientConfigBuilder::new("test-key").cost_tracking(true).build();
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(client.has_middleware());
    }

    #[test]
    fn middleware_active_with_in_flight_limit() {
        use crate::tower::InFlightLimitConfig;
        let config = ClientConfigBuilder::new("test-key")
            .in_flight_limit(InFlightLimitConfig { max_in_flight: Some(4) })
            .build();
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(client.has_middleware());
    }

    #[test]
    fn zero_in_flight_limit_is_rejected() {
        use crate::tower::InFlightLimitConfig;
        let config = ClientConfigBuilder::new("test-key")
            .in_flight_limit(InFlightLimitConfig { max_in_flight: Some(0) })
            .build();
        let error = match ManagedClient::new(config, None) {
            Ok(_) => panic!("zero limit should be rejected"),
            Err(error) => error,
        };
        assert!(matches!(error, LiterLlmError::BadRequest { status: 400, .. }));
    }

    /// Verify that tracing=false alone does not activate middleware.
    #[test]
    fn no_middleware_when_tracing_false() {
        let config = ClientConfigBuilder::new("test-key")
            .tracing(false)
            .cost_tracking(false)
            .build();
        let client = ManagedClient::new(config, None).expect("should build");
        assert!(!client.has_middleware());
    }
}
