//! Tower middleware that invokes user-defined hooks before and after requests.
//!
//! [`HooksLayer`] wraps any [`Service<LlmRequest>`] and calls registered
//! [`LlmHook`] implementations at three lifecycle points:
//!
//! - **`on_request`** — before the request is forwarded to the inner service.
//!   Returning `Err` from any hook short-circuits the chain (guardrail
//!   rejection).
//! - **`on_response`** — after a successful response from the inner service.
//! - **`on_error`** — when the inner service returns an error.
//!
//! Hooks are invoked sequentially in registration order.
//!
//! Attach a [`crate::observability::UsageSink`] via
//! [`HooksLayer::with_usage_sink`] to receive one
//! [`crate::observability::UsageEvent`] per completed request (success or
//! error). The sink call is best-effort: errors are logged and do not affect
//! the caller's response.
//!
//! # Example
//!
//! ```rust,ignore
//! use std::sync::Arc;
//! use liter_llm::tower::{HooksLayer, LlmHook, LlmService, TracingLayer};
//! use tower::ServiceBuilder;
//!
//! let hook: Arc<dyn LlmHook> = Arc::new(MyAuditHook);
//! let service = ServiceBuilder::new()
//!     .layer(HooksLayer::single(hook))
//!     .service(LlmService::new(client));
//! ```

use std::cell::Cell;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use futures_core::Stream;
use futures_util::FutureExt as _;
use tower::Layer;
use tower::Service;

use super::cache::{CACHE_STATE_CELL, current_cache_state};
use super::types::{LlmRequest, LlmResponse};
use crate::client::{BoxFuture, BoxStream};
use crate::error::{LiterLlmError, Result};
use crate::observability::usage::{CacheState, UsageEvent, UsageEventOutcome, UsageSinkErased};
use crate::tenant::TenantId;
use crate::types::{ChatCompletionChunk, Usage};

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Callback trait for observing and guarding LLM requests.
///
/// All methods have default no-op implementations, so consumers only need to
/// override the lifecycle points they care about.
#[cfg_attr(alef, alef(skip))]
pub trait LlmHook: Send + Sync + 'static {
    /// Called before the request is sent to the inner service.
    ///
    /// Return `Err` to short-circuit the entire service chain — this enables
    /// guardrail patterns such as content filtering or budget enforcement.
    fn on_request(&self, _req: &LlmRequest) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    /// Called after the inner service returns a successful response.
    fn on_response(&self, _req: &LlmRequest, _resp: &LlmResponse) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    /// Called when the inner service returns an error.
    fn on_error(&self, _req: &LlmRequest, _err: &LiterLlmError) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

/// Tower [`Layer`] that attaches [`LlmHook`] callbacks to a service.
///
/// Hooks are stored behind `Arc` so that the layer and all services it
/// produces share the same hook instances without cloning them.
#[derive(Clone)]
#[cfg_attr(alef, alef(skip))]
pub struct HooksLayer {
    hooks: Arc<Vec<Arc<dyn LlmHook>>>,
    usage_sink: Option<Arc<dyn UsageSinkErased>>,
}

impl HooksLayer {
    /// Create a new layer with the given list of hooks.
    ///
    /// Hooks are invoked sequentially in the order they appear in the vector.
    #[must_use]
    pub fn new(hooks: Vec<Arc<dyn LlmHook>>) -> Self {
        Self {
            hooks: Arc::new(hooks),
            usage_sink: None,
        }
    }

    /// Convenience constructor for a single hook.
    #[must_use]
    pub fn single(hook: Arc<dyn LlmHook>) -> Self {
        Self::new(vec![hook])
    }

    /// Attach a [`crate::observability::UsageSink`] that receives one
    /// [`crate::observability::UsageEvent`] per completed request.
    ///
    /// The sink is invoked after all post-hooks complete, on both the success
    /// and error paths. Emit errors are logged and do not propagate.
    #[must_use]
    pub fn with_usage_sink<S: crate::observability::UsageSink>(mut self, sink: Arc<S>) -> Self {
        self.usage_sink = Some(sink as Arc<dyn UsageSinkErased>);
        self
    }
}

impl<S> Layer<S> for HooksLayer {
    type Service = HooksService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HooksService {
            inner,
            hooks: Arc::clone(&self.hooks),
            usage_sink: self.usage_sink.clone(),
        }
    }
}

/// Tower service produced by [`HooksLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct HooksService<S> {
    inner: S,
    hooks: Arc<Vec<Arc<dyn LlmHook>>>,
    usage_sink: Option<Arc<dyn UsageSinkErased>>,
}

impl<S: Clone> Clone for HooksService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            hooks: Arc::clone(&self.hooks),
            usage_sink: self.usage_sink.clone(),
        }
    }
}

impl<S> Service<LlmRequest> for HooksService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let hooks = Arc::clone(&self.hooks);
        let usage_sink = self.usage_sink.clone();
        let req_clone = req.clone();

        // ~keep `on_request` is a rejection point, so the inner call must happen inside the
        // ~keep future, after the hooks have passed. Calling it here instead let a rejected
        // ~keep request run every inner layer's synchronous body first — and
        // ~keep ModelRateLimitService increments its RPM counter in the body of `call`, so a
        // ~keep burst of hook-rejected traffic consumed the window and starved legitimate
        // ~keep requests. Consume the polled-ready instance and leave a fresh standby clone,
        // ~keep matching GuardrailService and BudgetLedgerService.
        let standby = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, standby);

        Box::pin(async move {
            run_on_request_hooks(&hooks, &req_clone).await?;

            let start = Instant::now();

            let cancel_guard = usage_sink
                .as_ref()
                .map(|s| CancellationGuard::new(Arc::clone(s), req_clone.clone(), start));

            // ~keep Scope the task-local so cache layers can report state without changing service types.
            // ~keep Reuse an outer scope (`CacheStateLayer`) when one is active: nesting a second
            // ~keep cell would hide the cache's update from readers outside this service.
            // ~keep Read the cell before leaving the task-local scope so the cache state survives.
            let (inner_result, cache_state) = if CACHE_STATE_CELL.try_with(|_| ()).is_ok() {
                let result = inner.call(req).await;
                let state = current_cache_state();
                (result, state)
            } else {
                CACHE_STATE_CELL
                    .scope(Cell::new(CacheState::Bypass), async {
                        let result = inner.call(req).await;
                        let state = CACHE_STATE_CELL.with(|c| c.get());
                        (result, state)
                    })
                    .await
            };

            let latency_ms = start.elapsed().as_millis() as u64;
            let completion = Completion {
                hooks: &hooks,
                usage_sink,
                req: &req_clone,
                cancel_guard,
                latency_ms,
                cache_state,
            };
            match inner_result {
                Ok(resp) => completion.on_success(resp).await,
                Err(err) => completion.on_error(err).await,
            }
        })
    }
}

/// Run `future` in a fresh cache-state cell.
///
/// A hook may await another LLM call inline. Without a fresh cell that nested call inherits
/// the enclosing request's cache outcome, so a nested provider call under an outer cache hit
/// is treated as a hit and its spend is not charged, and a nested cache write replaces the
/// outcome the enclosing budget, rate-limit and cost layers read.
async fn in_isolated_cache_scope<F, T>(future: F) -> T
where
    F: Future<Output = T>,
{
    CACHE_STATE_CELL.scope(Cell::new(CacheState::Bypass), future).await
}

async fn run_on_request_hooks(hooks: &[Arc<dyn LlmHook>], req: &LlmRequest) -> Result<()> {
    for hook in hooks {
        // ~keep Isolate the synchronous part too: `LlmHook` methods are plain functions, so
        // ~keep any work they do before returning their future would otherwise run in the
        // ~keep enclosing request's cell. The returned future is then awaited in its own fresh
        // ~keep cell; awaiting it inside the creation scope is impossible because the hook
        // ~keep future borrows `&LlmResponse`, which is not `Sync`.
        let hook_future = CACHE_STATE_CELL.sync_scope(Cell::new(CacheState::Bypass), || hook.on_request(req));
        let result = in_isolated_cache_scope(AssertUnwindSafe(hook_future).catch_unwind()).await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_panic) => {
                tracing::error!("hook panicked during on_request");
                return Err(LiterLlmError::HookRejected {
                    message: "hook panicked".into(),
                });
            }
        }
    }
    Ok(())
}

/// Everything the post-call hook and usage-sink steps need once the inner call has finished.
struct Completion<'a> {
    hooks: &'a [Arc<dyn LlmHook>],
    usage_sink: Option<Arc<dyn UsageSinkErased>>,
    req: &'a LlmRequest,
    cancel_guard: Option<CancellationGuard>,
    latency_ms: u64,
    cache_state: CacheState,
}

impl Completion<'_> {
    async fn on_success(mut self, resp: LlmResponse) -> Result<LlmResponse> {
        for hook in self.hooks {
            let hook_future =
                CACHE_STATE_CELL.sync_scope(Cell::new(CacheState::Bypass), || hook.on_response(self.req, &resp));
            let hook_result = in_isolated_cache_scope(AssertUnwindSafe(hook_future).catch_unwind()).await;
            if hook_result.is_err() {
                tracing::error!("hook panicked during on_response");
            }
        }

        let resp = match resp {
            // ~keep A stream reports usage only on its final chunk, so its event
            // ~keep cannot be built here. Defer it to stream end instead of
            // ~keep emitting the zero-token event `resp.usage()` would produce.
            LlmResponse::ChatStream(stream) => return Ok(self.defer_stream(stream)),
            other => other,
        };

        if let Some(guard) = self.cancel_guard.take() {
            guard.disarm();
        }

        if let Some(sink) = self.usage_sink {
            let event = build_usage_event(
                self.req,
                &resp,
                self.latency_ms,
                UsageEventOutcome::Success,
                self.cache_state,
            );
            tokio::spawn(async move {
                if let Err(err) = sink.emit_erased(event).await {
                    tracing::warn!(
                        target: "gen_ai.usage",
                        error = %err,
                        "usage sink emit failed"
                    );
                }
            });
        }

        Ok(resp)
    }

    /// Defer the usage event of a streamed response until the stream ends.
    ///
    /// The cancellation guard stays armed inside the completion callback: a
    /// stream that runs to completion disarms it and emits one event with the
    /// final usage, finish reason and outcome, while a stream the caller drops
    /// leaves it armed so its `Drop` emits the single `Cancelled` event.
    fn defer_stream(self, stream: BoxStream<'static, Result<ChatCompletionChunk>>) -> LlmResponse {
        let Some(sink) = self.usage_sink else {
            return LlmResponse::ChatStream(stream);
        };

        let identity = UsageEventIdentity::from_request(self.req);
        let state = Arc::new(Mutex::new(StreamEventState::default()));
        let latency_ms = self.latency_ms;
        let cache_state = self.cache_state;
        let guard = self.cancel_guard;

        let tracked: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(StreamEventTracker {
            inner: stream,
            state: Arc::clone(&state),
        });
        let callback_state = Arc::clone(&state);

        let wrapped = crate::tower::cost::observe_stream_usage(tracked, move |usage| {
            let (abandoned, errored, finish_reason) = match callback_state.lock() {
                Ok(mut state) => (state.abandoned, state.errored, state.finish_reason.take()),
                Err(_) => (false, false, None),
            };

            if abandoned {
                // ~keep Keep the guard armed: dropping it emits the single
                // ~keep Cancelled event for the stream the caller abandoned.
                return;
            }

            if let Some(guard) = guard {
                guard.disarm();
            }

            let outcome = if errored {
                UsageEventOutcome::Error
            } else {
                UsageEventOutcome::Success
            };
            let event = build_usage_event_from_parts(
                &identity,
                UsageEventResponse {
                    usage: usage.as_ref(),
                    effective_model: None,
                    finish_reason,
                },
                latency_ms,
                outcome,
                cache_state,
            );

            // ~keep The callback runs synchronously inside `poll_next`; spawn so
            // ~keep a slow sink never blocks the caller draining the stream.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(err) = sink.emit_erased(event).await {
                        tracing::warn!(
                            target: "gen_ai.usage",
                            error = %err,
                            "usage sink emit failed for streamed request"
                        );
                    }
                });
            } else {
                tracing::warn!("no Tokio runtime available to emit the streamed usage event");
            }
        });

        LlmResponse::ChatStream(Box::pin(AbandonAwareStream { inner: wrapped, state }))
    }

    async fn on_error(mut self, err: LiterLlmError) -> Result<LlmResponse> {
        for hook in self.hooks {
            let hook_future =
                CACHE_STATE_CELL.sync_scope(Cell::new(CacheState::Bypass), || hook.on_error(self.req, &err));
            if in_isolated_cache_scope(AssertUnwindSafe(hook_future).catch_unwind())
                .await
                .is_err()
            {
                tracing::error!("hook panicked during on_error");
            }
        }

        if let Some(guard) = self.cancel_guard.take() {
            guard.disarm();
        }

        if let Some(sink) = self.usage_sink {
            let outcome = classify_error_outcome(&err);
            let event = build_error_usage_event(self.req, self.latency_ms, outcome, self.cache_state);
            tokio::spawn(async move {
                if let Err(sink_err) = sink.emit_erased(event).await {
                    tracing::warn!(
                        target: "gen_ai.usage",
                        error = %sink_err,
                        "usage sink emit failed on error path"
                    );
                }
            });
        }

        Err(err)
    }
}

/// Observations from a chat stream that are only known once it ends.
#[derive(Default)]
struct StreamEventState {
    /// Last non-`None` `finish_reason` seen on a chunk.
    finish_reason: Option<String>,
    /// Whether the stream yielded an error item.
    errored: bool,
    /// Whether the caller dropped the stream before it ended.
    abandoned: bool,
}

/// Pass-through stream adapter that records the finish reason and error status
/// needed by the deferred usage event.
struct StreamEventTracker {
    inner: BoxStream<'static, Result<ChatCompletionChunk>>,
    state: Arc<Mutex<StreamEventState>>,
}

impl Stream for StreamEventTracker {
    type Item = Result<ChatCompletionChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(reason) = chunk
                    .choices
                    .iter()
                    .filter_map(|c| c.finish_reason.as_ref())
                    .next_back()
                    && let Ok(mut state) = this.state.lock()
                {
                    state.finish_reason = Some(format!("{reason:?}").to_lowercase());
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                if let Ok(mut state) = this.state.lock() {
                    state.errored = true;
                }
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Stream wrapper that flags abandonment before the inner
/// `observe_stream_usage` adapter's `Drop` drains the stream.
///
/// The flag makes that completion callback skip the success/error event, leaving
/// the still-armed cancellation guard to emit the single `Cancelled` event. A
/// stream that already errored is not treated as abandoned: its error outcome
/// wins over cancellation.
struct AbandonAwareStream {
    inner: BoxStream<'static, Result<ChatCompletionChunk>>,
    state: Arc<Mutex<StreamEventState>>,
}

impl Stream for AbandonAwareStream {
    type Item = Result<ChatCompletionChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

impl Drop for AbandonAwareStream {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock()
            && !state.errored
        {
            state.abandoned = true;
        }
    }
}

/// RAII guard that emits a [`UsageEventOutcome::Cancelled`] event when dropped
/// while still armed.
///
/// The guard is created just before the inner service future is awaited and
/// disarmed immediately before the normal sink emit on both success and error
/// paths.  If the enclosing future is dropped mid-flight (caller cancellation),
/// the guard fires a fire-and-forget `Cancelled` event via [`tokio::spawn`].
struct CancellationGuard {
    /// The sink to emit to, wrapped in an `Option` so `disarm` can take it.
    inner: Option<CancellationGuardInner>,
}

struct CancellationGuardInner {
    sink: Arc<dyn UsageSinkErased>,
    req: LlmRequest,
    start: Instant,
}

impl CancellationGuard {
    fn new(sink: Arc<dyn UsageSinkErased>, req: LlmRequest, start: Instant) -> Self {
        Self {
            inner: Some(CancellationGuardInner { sink, req, start }),
        }
    }

    /// Disarm: drop the guard without firing the cancellation event.
    fn disarm(mut self) {
        self.inner = None;
    }
}

impl Drop for CancellationGuard {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else { return };

        let latency_ms = inner.start.elapsed().as_millis() as u64;
        let event = build_error_usage_event(&inner.req, latency_ms, UsageEventOutcome::Cancelled, CacheState::Bypass);
        let sink = inner.sink;

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = sink.emit_erased(event).await {
                    tracing::warn!(
                        target: "gen_ai.usage",
                        error = %err,
                        "usage sink emit failed for cancelled request"
                    );
                }
            });
        }
    }
}

/// Derive a stable `request_id` from the request's idempotency key,
/// falling back to a process-scoped counter.
fn request_id(req: &LlmRequest) -> String {
    req.idempotency_key
        .clone()
        .unwrap_or_else(|| REQUEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed).to_string())
}

/// Extract the provider prefix from a model string (the part before `/`).
fn provider_from_model(model: &str) -> String {
    model.split_once('/').map(|(prefix, _)| prefix).unwrap_or("").to_owned()
}

/// Map a `LiterLlmError` to a `UsageEventOutcome`.
fn classify_error_outcome(err: &LiterLlmError) -> UsageEventOutcome {
    match err {
        LiterLlmError::Timeout => UsageEventOutcome::TimedOut,
        _ => UsageEventOutcome::Error,
    }
}

/// Extract the provider-echoed model name from a response variant, when available.
///
/// Returns `None` for variants that do not carry a model field in their response
/// body (streaming chunks, speech bytes, transcription, rerank, list-models,
/// image generation).
fn effective_model_from_response(resp: &LlmResponse) -> Option<String> {
    match resp {
        LlmResponse::Chat(r) => Some(r.model.clone()),
        LlmResponse::Embed(r) => Some(r.model.clone()),
        LlmResponse::Moderate(r) => Some(r.model.clone()),
        LlmResponse::Ocr(r) => Some(r.model.clone()),
        LlmResponse::Search(r) => Some(r.model.clone()),
        LlmResponse::ChatStream(_)
        | LlmResponse::Speech(_)
        | LlmResponse::Transcribe(_)
        | LlmResponse::Rerank(_)
        | LlmResponse::ListModels(_)
        | LlmResponse::ImageGenerate(_) => None,
    }
}

/// Owned request fields needed to build a usage event once the request borrow
/// has ended (the streamed-response path builds its event after `call` returns).
struct UsageEventIdentity {
    tenant_id: Option<TenantId>,
    user_id: Option<String>,
    api_key_id: Option<String>,
    request_id: String,
    model: String,
    provider: String,
}

impl UsageEventIdentity {
    fn from_request(req: &LlmRequest) -> Self {
        let model = req.model().unwrap_or("").to_owned();
        let context = req.context();
        Self {
            tenant_id: req.tenant_id().cloned(),
            user_id: context.and_then(|c| c.user_id.clone()),
            api_key_id: context.and_then(|c| c.key_id.clone()),
            request_id: request_id(req),
            provider: provider_from_model(&model),
            model,
        }
    }
}

/// Build a `UsageEvent` from a successful response.
fn build_usage_event(
    req: &LlmRequest,
    resp: &LlmResponse,
    latency_ms: u64,
    outcome: UsageEventOutcome,
    cache_state: CacheState,
) -> UsageEvent {
    let finish_reason = match resp {
        LlmResponse::Chat(r) => r
            .choices
            .first()
            .and_then(|c| c.finish_reason.as_ref())
            .map(|fr| format!("{fr:?}").to_lowercase()),
        _ => None,
    };

    build_usage_event_from_parts(
        &UsageEventIdentity::from_request(req),
        UsageEventResponse {
            usage: resp.usage(),
            effective_model: effective_model_from_response(resp),
            finish_reason,
        },
        latency_ms,
        outcome,
        cache_state,
    )
}

/// Response-derived fields for a usage event.
struct UsageEventResponse<'a> {
    usage: Option<&'a Usage>,
    effective_model: Option<String>,
    finish_reason: Option<String>,
}

/// Build a `UsageEvent` from already-extracted response fields.
fn build_usage_event_from_parts(
    identity: &UsageEventIdentity,
    response: UsageEventResponse<'_>,
    latency_ms: u64,
    outcome: UsageEventOutcome,
    cache_state: CacheState,
) -> UsageEvent {
    let usage = response.usage;
    let prompt_tokens = usage.map_or(0, |u| u.prompt_tokens);
    let completion_tokens = usage.map_or(0, |u| u.completion_tokens);
    let total_tokens = usage.map_or(0, |u| u.total_tokens);
    let prompt_details = usage.and_then(|u| u.prompt_tokens_details.as_ref());
    let cached_tokens = prompt_details.map_or(0, |d| d.cached_tokens);
    let cache_creation_tokens = prompt_details.map_or(0, |d| d.cache_creation_tokens);
    let reasoning_tokens = usage
        .and_then(|u| u.completion_tokens_details.as_ref())
        .map_or(0, |d| d.reasoning_tokens);

    let cost_usd = usage
        .and_then(|usage| crate::cost::usage_cost(&identity.model, usage))
        .and_then(|f| rust_decimal::Decimal::try_from(f).ok())
        .unwrap_or(rust_decimal::Decimal::ZERO);

    UsageEvent {
        tenant_id: identity.tenant_id.clone(),
        user_id: identity.user_id.clone(),
        api_key_id: identity.api_key_id.clone(),
        request_id: identity.request_id.clone(),
        model: identity.model.clone(),
        provider: identity.provider.clone(),
        prompt_tokens,
        completion_tokens,
        cached_tokens,
        cache_creation_tokens,
        reasoning_tokens,
        total_tokens,
        cost_usd,
        cache_state,
        effective_model: response.effective_model,
        finish_reason: response.finish_reason,
        outcome,
        latency_ms,
        metadata: std::collections::HashMap::new(),
        received_at: std::time::SystemTime::now(),
    }
}

/// Build a `UsageEvent` for the error path (no response available).
fn build_error_usage_event(
    req: &LlmRequest,
    latency_ms: u64,
    outcome: UsageEventOutcome,
    cache_state: CacheState,
) -> UsageEvent {
    build_usage_event_from_parts(
        &UsageEventIdentity::from_request(req),
        UsageEventResponse {
            usage: None,
            effective_model: None,
            finish_reason: None,
        },
        latency_ms,
        outcome,
        cache_state,
    )
}

#[cfg(test)]
mod tests;
