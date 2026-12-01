//! Tower middleware that records estimated cost as a tracing span attribute.
//!
//! [`CostTrackingLayer`] wraps any [`Service<LlmRequest>`] and, after each
//! successful response, calculates the USD cost from the embedded pricing
//! registry and records it as `gen_ai.usage.cost` on the current tracing span.
//!
//! The layer is a no-op (zero overhead) for models not present in the pricing
//! registry — the span attribute is simply not recorded.
//!
//! # Cache hits
//!
//! A response served from the cache is not priced: the cached `usage` came from
//! a provider call that was already recorded, and no new spend was incurred.
//! The cache outcome is scoped by [`crate::tower::cache::CacheStateLayer`],
//! [`crate::tower::hooks::HooksLayer`], or this layer when neither is present.
//!
//! # Metrics
//!
//! With the `otel` feature this layer also emits `gen_ai.client.cost.usd` to the
//! process-global meter by default. [`CostTrackingLayer::with_meter`] routes that
//! observation to a layer-scoped meter instead.
//!
//! # Example
//!
//! ```rust,ignore
//! use liter_llm::tower::{CostTrackingLayer, LlmService, TracingLayer};
//! use tower::ServiceBuilder;
//!
//! let client = liter_llm::DefaultClient::new(config, None)?;
//! let service = ServiceBuilder::new()
//!     .layer(TracingLayer)
//!     .layer(CostTrackingLayer)
//!     .service(LlmService::new(client));
//! ```

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use tower::Layer;
use tower::Service;

use super::cache::observe_cache_state;
use super::metrics::MetricsInstruments;
use super::types::{LlmRequest, LlmResponse};
use crate::client::{BoxFuture, BoxStream};
use crate::cost;
use crate::cost::PricingSource;
use crate::error::{LiterLlmError, Result};
use crate::types::{ChatCompletionChunk, Usage};

/// Wrap a `ChatStream` response so that `on_complete` runs once, with the last
/// [`Usage`] value observed across all chunks (`None` if the stream never
/// carried usage), when the stream is exhausted.
///
/// # Why this closes the streaming-accounting gap
///
/// [`LlmResponse::usage`][super::types::LlmResponse::usage] always returns
/// `None` for the `ChatStream` variant — usage is only known once the stream
/// has been fully consumed (typically arriving on the final chunk, when the
/// caller set `stream_options.include_usage`). Accounting layers that only
/// inspect `resp.usage()` immediately after the inner service returns
/// (budget enforcement, cost tracking, rate limiting) therefore silently
/// skip every streamed request.
///
/// The wrapper adds no buffering: chunks pass through as the provider sends
/// them, and a `poll_next` hook watches for a `usage` field and fires
/// `on_complete` when the stream ends.
///
/// `on_complete` runs synchronously inside `poll_next`; callers that need to
/// perform async work (e.g. writing to a remote [`crate::tower::budget::BudgetLedger`])
/// must spawn their own task rather than block here.
///
/// # Caller contract
///
/// An abandoned stream still reports the spend it incurred: `Drop` hands the
/// unfinished stream to a Tokio task that drains it to the usage-bearing final
/// chunk and then runs `on_complete`. The wrapped stream is a live provider
/// response, so `Drop` itself never polls it — polling HTTP body I/O there can
/// panic when no reactor is running (an aborted task, a drop during runtime
/// shutdown), and a panic raised while unwinding aborts the process. Without a
/// current runtime, `on_complete` runs immediately with the usage seen so far. ~keep
#[cfg_attr(alef, alef(skip))]
pub fn observe_stream_usage<F>(
    stream: BoxStream<'static, Result<ChatCompletionChunk>>,
    on_complete: F,
) -> BoxStream<'static, Result<ChatCompletionChunk>>
where
    F: FnOnce(Option<Usage>) + Send + 'static,
{
    Box::pin(UsageObservingStream {
        inner: stream,
        last_usage: None,
        on_complete: Some(Box::new(on_complete)),
    })
}

/// `Stream` adapter backing [`observe_stream_usage`].
///
/// All fields are `Unpin` (`BoxStream` is `Pin<Box<..>>`, which is always
/// `Unpin`; `Option<Usage>` and `Option<Box<dyn FnOnce..>>` are both `Unpin`),
/// so `poll_next` can use `self.get_mut()` without pin-projection machinery.
struct UsageObservingStream {
    inner: BoxStream<'static, Result<ChatCompletionChunk>>,
    last_usage: Option<Usage>,
    on_complete: Option<Box<dyn FnOnce(Option<Usage>) + Send>>,
}

impl Stream for UsageObservingStream {
    type Item = Result<ChatCompletionChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if chunk.usage.is_some() {
                    this.last_usage.clone_from(&chunk.usage);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => {
                if let Some(cb) = this.on_complete.take() {
                    cb(this.last_usage.take());
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Upper bound on chunks drained for an abandoned stream.
///
/// Only a stream that is both infinite and always-ready could reach this; the
/// bound exists so the drain task cannot spin forever. ~keep
const DROP_DRAIN_CHUNK_LIMIT: usize = 100_000;

/// Upper bound on how long an abandoned stream is drained.
///
/// A provider that never sends another chunk would otherwise park the drain
/// task forever and keep the budget reservation it settles on drop. Expiry
/// drops the drain, whose [`DrainSettlement`] then settles with the usage seen
/// so far or releases. Generous enough for a normal provider to finish its
/// final usage chunk. ~keep
const DROP_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

impl Drop for UsageObservingStream {
    fn drop(&mut self) {
        let Some(on_complete) = self.on_complete.take() else {
            // ~keep The stream ran to completion and poll_next already settled.
            return;
        };

        // ~keep The caller abandoned the stream, so poll_next never reached its
        // ~keep terminal arm and this request's spend would go unrecorded entirely —
        // ~keep letting a client consume provider tokens for free by repeatedly
        // ~keep starting streams and dropping them. Usage normally arrives only in
        // ~keep the final chunk, so keep reading the provider response on a task.
        // ~keep Same tokio::runtime::Handle::try_current() convention as hooks.rs's CancellationGuard.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            if self.last_usage.is_none() {
                tracing::warn!("no Tokio runtime to drain an abandoned stream; spend not recorded");
            }
            on_complete(self.last_usage.take());
            return;
        };
        let inner = std::mem::replace(&mut self.inner, Box::pin(futures_util::stream::empty()));
        let last_usage = self.last_usage.take();
        handle.spawn(drain_with_timeout(inner, last_usage, on_complete, DROP_DRAIN_TIMEOUT));
    }
}

/// Drain `inner` for at most `timeout`, then drop the drain.
///
/// Expiry drops [`drain_abandoned_stream`], whose [`DrainSettlement`] settles
/// with the usage seen so far or releases the reservation.
async fn drain_with_timeout(
    inner: BoxStream<'static, Result<ChatCompletionChunk>>,
    last_usage: Option<Usage>,
    on_complete: Box<dyn FnOnce(Option<Usage>) + Send>,
    timeout: Duration,
) {
    let drain = drain_abandoned_stream(inner, last_usage, on_complete);
    if tokio::time::timeout(timeout, drain).await.is_err() {
        tracing::warn!("abandoned stream drain timed out; settling with the usage seen so far");
    }
}

/// Settles spend with the usage seen so far if the drain task is cancelled
/// (runtime shutdown, aborted task) before it reaches the end of the stream. ~keep
struct DrainSettlement {
    last_usage: Option<Usage>,
    on_complete: Option<Box<dyn FnOnce(Option<Usage>) + Send>>,
}

impl Drop for DrainSettlement {
    fn drop(&mut self) {
        if let Some(on_complete) = self.on_complete.take() {
            on_complete(self.last_usage.take());
        }
    }
}

/// Read an abandoned stream to its end so the final chunk's usage settles spend.
async fn drain_abandoned_stream(
    mut inner: BoxStream<'static, Result<ChatCompletionChunk>>,
    last_usage: Option<Usage>,
    on_complete: Box<dyn FnOnce(Option<Usage>) + Send>,
) {
    let mut settlement = DrainSettlement {
        last_usage,
        on_complete: Some(on_complete),
    };

    for _ in 0..DROP_DRAIN_CHUNK_LIMIT {
        match std::future::poll_fn(|cx| inner.as_mut().poll_next(cx)).await {
            Some(Ok(chunk)) => {
                if chunk.usage.is_some() {
                    settlement.last_usage = chunk.usage;
                }
            }
            Some(Err(_)) | None => break,
        }
    }

    if settlement.last_usage.is_none() {
        tracing::warn!("streamed usage unavailable on abandoned stream; spend not recorded");
    }
}

/// Tower [`Layer`] that records estimated USD cost on the current tracing span.
///
/// After each successful response the layer calls [`cost::usage_cost`] and
/// records the result as `gen_ai.usage.cost` using
/// [`tracing::Span::record`].  If the model is not in the pricing registry the
/// attribute is simply omitted.
#[cfg_attr(alef, alef(skip))]
pub struct CostTrackingLayer;

impl CostTrackingLayer {
    /// Build a cost-tracking layer whose costs resolve through `pricing`, with
    /// the embedded catalog as fallback. See [`PricingSource`].
    #[must_use]
    pub fn with_pricing_source(pricing: Arc<dyn PricingSource>) -> SourcedCostTrackingLayer {
        SourcedCostTrackingLayer {
            pricing: Some(pricing),
            instruments: None,
        }
    }

    /// Build a cost-tracking layer that records `gen_ai.client.cost.usd` into
    /// `meter` instead of the process-global meter installed by
    /// [`crate::tower::metrics::init_meter`].
    #[must_use]
    #[cfg(feature = "otel")]
    #[cfg_attr(alef, alef(skip))]
    pub fn with_meter(meter: opentelemetry::metrics::Meter) -> SourcedCostTrackingLayer {
        SourcedCostTrackingLayer {
            pricing: None,
            instruments: Some(MetricsInstruments::new(&meter)),
        }
    }
}

impl<S> Layer<S> for CostTrackingLayer {
    type Service = CostTrackingService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CostTrackingService {
            inner,
            pricing: None,
            instruments: None,
        }
    }
}

/// Cost-tracking layer configured with an optional [`PricingSource`] and/or a
/// scoped metrics meter.
///
/// Build with [`CostTrackingLayer::with_pricing_source`] and/or
/// [`CostTrackingLayer::with_meter`]; [`CostTrackingLayer`] itself stays
/// catalog-only and uses the global meter.
#[cfg_attr(alef, alef(skip))]
pub struct SourcedCostTrackingLayer {
    pricing: Option<Arc<dyn PricingSource>>,
    instruments: Option<MetricsInstruments>,
}

impl SourcedCostTrackingLayer {
    /// Also record `gen_ai.client.cost.usd` into `meter` instead of the
    /// process-global meter.
    #[must_use]
    #[cfg(feature = "otel")]
    #[cfg_attr(alef, alef(skip))]
    pub fn with_meter(mut self, meter: opentelemetry::metrics::Meter) -> Self {
        self.instruments = Some(MetricsInstruments::new(&meter));
        self
    }
}

#[cfg_attr(alef, alef(skip))]
impl<S> Layer<S> for SourcedCostTrackingLayer {
    type Service = CostTrackingService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CostTrackingService {
            inner,
            pricing: self.pricing.clone(),
            instruments: self.instruments.clone(),
        }
    }
}

/// Tower service produced by [`CostTrackingLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct CostTrackingService<S> {
    inner: S,
    pricing: Option<Arc<dyn PricingSource>>,
    instruments: Option<MetricsInstruments>,
}

impl<S> Clone for CostTrackingService<S>
where
    S: Clone,
{
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            pricing: self.pricing.clone(),
            instruments: self.instruments.clone(),
        }
    }
}

impl<S> Service<LlmRequest> for CostTrackingService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let model = req.model().map(ToOwned::to_owned);
        let operation = req.operation_name();
        let pricing = self.pricing.clone();
        let instruments = self.instruments.clone();
        let fut = self.inner.call(req);

        Box::pin(async move {
            let (resp, cache_hit) = observe_cache_state(fut).await;
            let resp = resp?;
            // ~keep Capture the span while still inside the caller's instrumented scope (e.g. TracingLayer's
            // ~keep `gen_ai` span); the ChatStream branch below records onto this handle after that scope exits.
            let span = tracing::Span::current();

            match resp {
                LlmResponse::ChatStream(stream) => {
                    let model_for_completion = model.clone();
                    let instruments_for_completion = instruments.clone();
                    let wrapped = observe_stream_usage(stream, move |usage| {
                        record_cost_for_usage(
                            pricing.as_deref(),
                            model_for_completion.as_deref(),
                            usage.as_ref(),
                            operation,
                            &span,
                            instruments_for_completion.as_ref(),
                        );
                    });
                    Ok(LlmResponse::ChatStream(wrapped))
                }
                other => {
                    if !cache_hit {
                        record_cost(
                            pricing.as_deref(),
                            &model,
                            &other,
                            operation,
                            &span,
                            instruments.as_ref(),
                        );
                    }
                    Ok(other)
                }
            }
        })
    }
}

/// Extract usage from the response and record an estimated cost on `span` as
/// `gen_ai.usage.cost`.
fn record_cost(
    pricing: Option<&dyn PricingSource>,
    model: &Option<String>,
    resp: &LlmResponse,
    operation: &str,
    span: &tracing::Span,
    instruments: Option<&MetricsInstruments>,
) {
    record_cost_for_usage(pricing, model.as_deref(), resp.usage(), operation, span, instruments);
}

/// Compute and record an estimated cost from an already-extracted `(model,
/// usage)` pair. Shared by the non-streaming path (`record_cost`, usage
/// available immediately) and the `ChatStream` completion callback (usage
/// only known once the stream has been fully consumed).
fn record_cost_for_usage(
    pricing: Option<&dyn PricingSource>,
    model: Option<&str>,
    usage: Option<&Usage>,
    operation: &str,
    span: &tracing::Span,
    instruments: Option<&MetricsInstruments>,
) {
    let Some(model_name) = model else { return };
    let Some(usage) = usage else { return };

    if let Some(usd) = cost::usage_cost_with_source(pricing, model_name, usage) {
        span.record("gen_ai.usage.cost", usd);

        // ~keep `model` here may carry a "provider/model" prefix (e.g. "openai/gpt-4"),
        // ~keep matching the convention MetricsService uses for the `gen_ai.system` label.
        // ~keep Both branches are no-ops when the `otel` feature is off.
        let system = model_name.split_once('/').map_or("", |(prefix, _)| prefix);
        match instruments {
            Some(instruments) => instruments.record_cost_usd(system, model_name, operation, usd),
            None => crate::tower::metrics::record_cost_usd(system, model_name, operation, usd),
        }
    }
}

#[cfg(test)]
mod tests {
    use tower::Layer as _;
    use tower::Service as _;

    use crate::tower::service::LlmService;
    use crate::tower::types::{LlmRequest, LlmResponse};
    use crate::types::audio::{CreateSpeechRequest, CreateTranscriptionRequest, TranscriptionResponse};
    use crate::types::image::{CreateImageRequest, ImagesResponse};
    use crate::types::moderation::{ModerationRequest, ModerationResponse};
    use crate::types::ocr::{OcrRequest, OcrResponse};
    use crate::types::rerank::{RerankRequest, RerankResponse};
    use crate::types::search::{SearchRequest, SearchResponse};
    use crate::types::{
        AssistantMessage, ChatCompletionRequest, ChatCompletionResponse, Choice, EmbeddingObject, EmbeddingRequest,
        EmbeddingResponse, FinishReason, Message, ModelsListResponse, SystemMessage, Usage,
    };
    use crate::{
        client::{BoxFuture, BoxStream, LlmClient},
        error::{LiterLlmError, Result},
        types::ChatCompletionChunk,
    };

    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use futures_core::Stream;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    use crate::tower::tests_common::{CACHE_PRICED_MODEL, CACHE_PRICED_USAGE_COST, cache_priced_usage};

    use super::{CostTrackingLayer, record_cost_for_usage};

    struct EmptyStream;

    impl Stream for EmptyStream {
        type Item = Result<ChatCompletionChunk>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(None)
        }
    }

    #[derive(Clone)]
    struct PricedMockClient {
        #[allow(dead_code)]
        model: String,
    }

    impl LlmClient for PricedMockClient {
        fn chat(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
            let model = req.model.clone();
            let resp = ChatCompletionResponse {
                id: "test".into(),
                object: "chat.completion".into(),
                created: 0,
                model,
                choices: vec![Choice {
                    index: 0,
                    message: AssistantMessage {
                        content: Some("hi".into()),
                        name: None,
                        tool_calls: None,
                        refusal: None,
                        function_call: None,
                        reasoning_content: None,
                        thinking_blocks: None,
                        thought_signatures: None,
                        server_tool_blocks: None,
                        citations: None,
                    },
                    finish_reason: Some(FinishReason::Stop),
                    logprobs: None,
                }],
                usage: Some(Usage {
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    total_tokens: 150,
                    prompt_tokens_details: None,
                    completion_tokens_details: None,
                }),
                system_fingerprint: None,
                service_tier: None,
            };
            Box::pin(async move { Ok(resp) })
        }

        fn chat_stream(
            &self,
            _req: ChatCompletionRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
            Box::pin(async move {
                let stream: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(EmptyStream);
                Ok(stream)
            })
        }

        fn embed(&self, req: EmbeddingRequest) -> BoxFuture<'_, Result<EmbeddingResponse>> {
            let model = req.model.clone();
            let resp = EmbeddingResponse {
                object: "list".into(),
                data: vec![EmbeddingObject {
                    object: "embedding".into(),
                    embedding: vec![0.1],
                    index: 0,
                }],
                model,
                usage: Some(Usage {
                    prompt_tokens: 10,
                    completion_tokens: 0,
                    total_tokens: 10,
                    prompt_tokens_details: None,
                    completion_tokens_details: None,
                }),
            };
            Box::pin(async move { Ok(resp) })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<ModelsListResponse>> {
            Box::pin(async move {
                Ok(ModelsListResponse {
                    object: "list".into(),
                    data: vec![],
                })
            })
        }

        fn image_generate(&self, _req: CreateImageRequest) -> BoxFuture<'_, Result<ImagesResponse>> {
            Box::pin(async move {
                Ok(ImagesResponse {
                    created: 0,
                    data: vec![],
                })
            })
        }

        fn speech(&self, _req: CreateSpeechRequest) -> BoxFuture<'_, Result<bytes::Bytes>> {
            Box::pin(async move { Ok(bytes::Bytes::new()) })
        }

        fn transcribe(&self, _req: CreateTranscriptionRequest) -> BoxFuture<'_, Result<TranscriptionResponse>> {
            Box::pin(async move {
                Ok(TranscriptionResponse {
                    text: String::new(),
                    language: None,
                    duration: None,
                    segments: None,
                })
            })
        }

        fn moderate(&self, _req: ModerationRequest) -> BoxFuture<'_, Result<ModerationResponse>> {
            Box::pin(async move {
                Ok(ModerationResponse {
                    id: String::new(),
                    model: String::new(),
                    results: vec![],
                })
            })
        }

        fn rerank(&self, _req: RerankRequest) -> BoxFuture<'_, Result<RerankResponse>> {
            Box::pin(async move {
                Ok(RerankResponse {
                    id: None,
                    results: vec![],
                    meta: None,
                })
            })
        }

        fn search(&self, _req: SearchRequest) -> BoxFuture<'_, Result<SearchResponse>> {
            Box::pin(async {
                Err(LiterLlmError::EndpointNotSupported {
                    endpoint: "search".into(),
                    provider: "mock".into(),
                })
            })
        }

        fn ocr(&self, _req: OcrRequest) -> BoxFuture<'_, Result<OcrResponse>> {
            Box::pin(async {
                Err(LiterLlmError::EndpointNotSupported {
                    endpoint: "ocr".into(),
                    provider: "mock".into(),
                })
            })
        }
    }

    fn chat_req(model: &str) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: model.into(),
            messages: vec![Message::System(SystemMessage {
                content: "test".into(),
                name: None,
                cache_control: None,
            })],
            ..Default::default()
        }
    }

    /// CostTrackingLayer passes through the response unchanged for a known model.
    #[tokio::test]
    async fn cost_tracking_passes_through_chat_response_for_known_model() {
        let inner = LlmService::new(PricedMockClient { model: "gpt-4".into() });
        let mut svc = CostTrackingLayer.layer(inner);
        let resp = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("should succeed");
        match resp {
            LlmResponse::Chat(r) => {
                assert_eq!(r.model, "gpt-4");
                let cost = r.estimated_cost().expect("gpt-4 must have pricing");
                assert!((cost - 0.006).abs() < 1e-9, "unexpected cost: {cost}");
            }
            other => panic!("expected Chat response, got {:?}", std::mem::discriminant(&other)),
        }
    }

    /// CostTrackingLayer is a no-op (does not panic) for unknown models.
    #[tokio::test]
    async fn cost_tracking_no_op_for_unknown_model() {
        let inner = LlmService::new(PricedMockClient {
            model: "unknown-model".into(),
        });
        let mut svc = CostTrackingLayer.layer(inner);
        let resp = svc
            .call(LlmRequest::Chat(chat_req("unknown-model")))
            .await
            .expect("should succeed without error");
        assert!(matches!(resp, LlmResponse::Chat(_)));
    }

    /// CostTrackingLayer propagates errors from the inner service.
    #[tokio::test]
    async fn cost_tracking_propagates_inner_errors() {
        use crate::client::{BoxFuture, BoxStream, LlmClient};
        use crate::tower::service::LlmService;

        #[derive(Clone)]
        struct AlwaysErrorClient;

        impl LlmClient for AlwaysErrorClient {
            fn chat(&self, _req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }
            fn chat_stream(
                &self,
                _req: ChatCompletionRequest,
            ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
                Box::pin(async move {
                    let stream: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(EmptyStream);
                    Ok(stream)
                })
            }
            fn embed(&self, _req: EmbeddingRequest) -> BoxFuture<'_, Result<EmbeddingResponse>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }
            fn list_models(&self) -> BoxFuture<'_, Result<ModelsListResponse>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }
            fn image_generate(&self, _req: CreateImageRequest) -> BoxFuture<'_, Result<ImagesResponse>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }
            fn speech(&self, _req: CreateSpeechRequest) -> BoxFuture<'_, Result<bytes::Bytes>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }
            fn transcribe(&self, _req: CreateTranscriptionRequest) -> BoxFuture<'_, Result<TranscriptionResponse>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }
            fn moderate(&self, _req: ModerationRequest) -> BoxFuture<'_, Result<ModerationResponse>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }
            fn rerank(&self, _req: RerankRequest) -> BoxFuture<'_, Result<RerankResponse>> {
                Box::pin(async { Err(LiterLlmError::Timeout) })
            }

            fn search(&self, _req: SearchRequest) -> BoxFuture<'_, Result<SearchResponse>> {
                Box::pin(async {
                    Err(LiterLlmError::EndpointNotSupported {
                        endpoint: "search".into(),
                        provider: "mock".into(),
                    })
                })
            }

            fn ocr(&self, _req: OcrRequest) -> BoxFuture<'_, Result<OcrResponse>> {
                Box::pin(async {
                    Err(LiterLlmError::EndpointNotSupported {
                        endpoint: "ocr".into(),
                        provider: "mock".into(),
                    })
                })
            }
        }

        let inner = LlmService::new(AlwaysErrorClient);
        let mut svc = CostTrackingLayer.layer(inner);
        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should propagate inner error");
        assert!(matches!(err, LiterLlmError::Timeout));
    }

    /// A stream that yields a fixed sequence of items then ends.
    struct VecStream<T> {
        items: std::collections::VecDeque<T>,
    }

    impl<T: Unpin> Stream for VecStream<T> {
        type Item = T;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.items.pop_front())
        }
    }

    fn chunk(usage: Option<Usage>) -> Result<ChatCompletionChunk> {
        Ok(ChatCompletionChunk {
            id: "chunk".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "gpt-4".into(),
            choices: vec![],
            usage,
            system_fingerprint: None,
            service_tier: None,
        })
    }

    /// Regression for the "streaming bypasses accounting" bug: `LlmResponse::usage()`
    /// always returns `None` for `ChatStream`, so any layer that only inspects the
    /// immediate response silently skips every streamed request. `observe_stream_usage`
    /// must still surface the usage carried on the final chunk to its completion callback.
    #[tokio::test]
    async fn observe_stream_usage_reports_usage_from_final_chunk() {
        use futures_util::StreamExt as _;

        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        };

        let inner: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(VecStream {
            items: std::collections::VecDeque::from([chunk(None), chunk(None), chunk(Some(usage.clone()))]),
        });

        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed_for_cb = std::sync::Arc::clone(&observed);
        let mut wrapped = super::observe_stream_usage(inner, move |u| {
            *observed_for_cb.lock().expect("test mutex must not be poisoned") = Some(u);
        });

        let mut yielded = 0;
        while wrapped.next().await.is_some() {
            yielded += 1;
        }

        assert_eq!(yielded, 3, "all chunks must still be yielded to the caller");
        let recorded = observed.lock().expect("test mutex must not be poisoned").clone();
        assert_eq!(
            recorded,
            Some(Some(usage)),
            "on_complete must fire exactly once with the usage from the final chunk"
        );
    }

    /// When no chunk carries usage, `on_complete` must still fire (exactly once)
    /// with `None`, so callers can distinguish "stream observed, no usage reported"
    /// from "callback never ran".
    #[tokio::test]
    async fn observe_stream_usage_reports_none_when_no_chunk_has_usage() {
        use futures_util::StreamExt as _;

        let inner: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(VecStream {
            items: std::collections::VecDeque::from([chunk(None), chunk(None)]),
        });

        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_cb = std::sync::Arc::clone(&observed);
        let mut wrapped = super::observe_stream_usage(inner, move |u| {
            observed_for_cb.lock().expect("test mutex must not be poisoned").push(u);
        });

        while wrapped.next().await.is_some() {}

        let recorded = observed.lock().expect("test mutex must not be poisoned").clone();
        assert_eq!(recorded, vec![None], "on_complete must fire exactly once, with None");
    }

    /// An abandoned stream whose provider never sends another chunk must not
    /// hold its reservation forever: the bounded drain drops and settles.
    #[tokio::test]
    async fn abandoned_stream_drain_times_out_and_settles() {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_cb = std::sync::Arc::clone(&observed);
        let inner: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(futures_util::stream::pending());

        super::drain_with_timeout(
            inner,
            None,
            Box::new(move |usage| {
                observed_for_cb
                    .lock()
                    .expect("test mutex must not be poisoned")
                    .push(usage);
            }),
            std::time::Duration::from_millis(10),
        )
        .await;

        let recorded = observed.lock().expect("test mutex must not be poisoned").clone();
        assert_eq!(
            recorded,
            vec![None],
            "a timed-out drain must settle once with the usage seen so far"
        );
    }

    /// A live provider stream whose chunks arrive only when the test sends them.
    struct ChannelStream(tokio::sync::mpsc::UnboundedReceiver<Result<ChatCompletionChunk>>);

    impl Stream for ChannelStream {
        type Item = Result<ChatCompletionChunk>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }

    /// A stream abandoned while its provider is still generating must settle
    /// with the final chunk's usage once that chunk arrives, not when dropped.
    #[tokio::test]
    async fn abandoned_live_stream_settles_with_usage_from_later_final_chunk() {
        use futures_util::StreamExt as _;

        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        };
        let (provider, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (settled, observed) = tokio::sync::oneshot::channel();
        let mut wrapped = super::observe_stream_usage(Box::pin(ChannelStream(receiver)), move |u| {
            let _ = settled.send(u);
        });

        provider.send(chunk(None)).expect("stream must accept the first chunk");
        assert!(wrapped.next().await.is_some(), "first chunk must reach the caller");
        drop(wrapped);

        provider
            .send(chunk(Some(usage.clone())))
            .expect("drain task must keep reading the abandoned stream");
        drop(provider);

        let recorded = tokio::time::timeout(std::time::Duration::from_secs(2), observed)
            .await
            .expect("abandoned stream must settle once it ends")
            .expect("on_complete must run");
        assert_eq!(recorded, Some(usage), "spend must use the usage from the final chunk");
    }

    /// If the drain task is cancelled before the stream ends (runtime shutdown),
    /// the usage seen so far must still settle exactly once.
    #[test]
    fn cancelled_drain_settles_with_usage_seen_so_far() {
        use futures_util::StreamExt as _;

        let usage = Usage {
            prompt_tokens: 7,
            completion_tokens: 3,
            total_tokens: 10,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        };
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_cb = std::sync::Arc::clone(&observed);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let (provider, receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut wrapped = super::observe_stream_usage(Box::pin(ChannelStream(receiver)), move |u| {
                observed_for_cb.lock().expect("test mutex must not be poisoned").push(u);
            });
            provider.send(chunk(Some(usage.clone()))).expect("first chunk");
            assert!(wrapped.next().await.is_some());
            drop(wrapped);
            tokio::task::yield_now().await;
            // The sender stays alive, so the drain task never reaches the end of the stream.
            std::mem::forget(provider);
        });
        drop(runtime);

        let recorded = observed.lock().expect("test mutex must not be poisoned").clone();
        assert_eq!(
            recorded,
            vec![Some(usage)],
            "cancelled drain must settle once with the seen usage"
        );
    }

    /// A stream that fails the test if it is ever polled.
    struct PanicOnPoll;

    impl Stream for PanicOnPoll {
        type Item = Result<ChatCompletionChunk>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            panic!("an abandoned stream must not be polled from Drop");
        }
    }

    /// Without a Tokio runtime, dropping must not touch the provider stream and
    /// must settle immediately with the usage observed so far.
    #[test]
    fn abandoned_stream_without_runtime_settles_without_polling() {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_cb = std::sync::Arc::clone(&observed);
        let wrapped = super::observe_stream_usage(Box::pin(PanicOnPoll), move |u| {
            observed_for_cb.lock().expect("test mutex must not be poisoned").push(u);
        });

        drop(wrapped);

        let recorded = observed.lock().expect("test mutex must not be poisoned").clone();
        assert_eq!(recorded, vec![None], "on_complete must run once, synchronously");
    }

    /// Captures the value of the `gen_ai.usage.cost` span field.
    #[derive(Clone, Default)]
    struct CostFieldCapture(Arc<Mutex<Option<f64>>>);

    impl Visit for CostFieldCapture {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "gen_ai.usage.cost"
                && let Ok(parsed) = format!("{value:?}").parse::<f64>()
            {
                *self.0.lock().expect("test mutex must not be poisoned") = Some(parsed);
            }
        }
    }

    /// Minimal subscriber that records span field values without pulling in
    /// `tracing-subscriber`.
    ///
    /// It tracks entered spans because `Subscriber::current_span` defaults to "unknown": the
    /// cost layer captures `tracing::Span::current()`, so a subscriber that skipped this would
    /// silently record nothing and let every assertion here pass for the wrong reason.
    struct CostFieldSubscriber {
        capture: CostFieldCapture,
        spans: std::sync::Mutex<std::collections::HashMap<u64, &'static Metadata<'static>>>,
        entered: std::sync::Mutex<Vec<(Id, &'static Metadata<'static>)>>,
        next_id: std::sync::atomic::AtomicU64,
    }

    impl CostFieldSubscriber {
        fn new(capture: CostFieldCapture) -> Self {
            Self {
                capture,
                spans: std::sync::Mutex::new(std::collections::HashMap::new()),
                entered: std::sync::Mutex::new(Vec::new()),
                next_id: std::sync::atomic::AtomicU64::new(1),
            }
        }
    }

    impl Subscriber for CostFieldSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.spans
                .lock()
                .expect("test mutex must not be poisoned")
                .insert(id, attrs.metadata());
            Id::from_u64(id)
        }

        fn record(&self, _span: &Id, values: &Record<'_>) {
            values.record(&mut self.capture.clone());
        }

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
        fn event(&self, _event: &Event<'_>) {}

        fn enter(&self, span: &Id) {
            let metadata = self
                .spans
                .lock()
                .expect("test mutex must not be poisoned")
                .get(&span.into_u64())
                .copied();
            if let Some(metadata) = metadata {
                self.entered
                    .lock()
                    .expect("test mutex must not be poisoned")
                    .push((span.clone(), metadata));
            }
        }

        fn exit(&self, span: &Id) {
            let mut entered = self.entered.lock().expect("test mutex must not be poisoned");
            if entered.last().is_some_and(|(id, _)| id == span) {
                entered.pop();
            }
        }

        fn current_span(&self) -> tracing_core::span::Current {
            let entered = self.entered.lock().expect("test mutex must not be poisoned");
            match entered.last() {
                Some((id, metadata)) => tracing_core::span::Current::new(id.clone(), metadata),
                None => tracing_core::span::Current::none(),
            }
        }
    }

    /// The cost layer prices a usage with cache reads and writes through the
    /// same path as every other layer, so it records the cache-write surcharge.
    #[test]
    fn cost_tracking_prices_cache_creation_tokens() {
        let capture = CostFieldCapture::default();
        let subscriber = CostFieldSubscriber::new(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("gen_ai", "gen_ai.usage.cost" = tracing::field::Empty);
            record_cost_for_usage(
                None,
                Some(CACHE_PRICED_MODEL),
                Some(&cache_priced_usage()),
                "chat",
                &span,
                None,
            );
        });

        let recorded = capture
            .0
            .lock()
            .expect("test mutex must not be poisoned")
            .expect("a priced model must record a cost");
        assert!(
            (recorded - CACHE_PRICED_USAGE_COST).abs() < 1e-12,
            "expected {}, got {recorded}",
            CACHE_PRICED_USAGE_COST
        );
    }

    /// A caller-supplied source replaces catalog rates for the same model: the
    /// mock usage (10 prompt + 5 completion tokens) costs $0.02 at $0.001 and
    /// $0.002 per token, not the fixture catalog's cost.
    #[test]
    fn cost_tracking_prices_through_a_custom_source() {
        struct FlatSource;

        impl crate::cost::PricingSource for FlatSource {
            fn price(&self, model: &str) -> Option<crate::cost::ModelPricing> {
                (model == CACHE_PRICED_MODEL).then(|| crate::cost::ModelPricing {
                    input_cost_per_token: 1e-3,
                    output_cost_per_token: 2e-3,
                    ..Default::default()
                })
            }
        }

        let capture = CostFieldCapture::default();
        let subscriber = CostFieldSubscriber::new(capture.clone());
        let usage = Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        };
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("gen_ai", "gen_ai.usage.cost" = tracing::field::Empty);
            record_cost_for_usage(
                Some(&FlatSource),
                Some(CACHE_PRICED_MODEL),
                Some(&usage),
                "chat",
                &span,
                None,
            );
        });

        let recorded = capture
            .0
            .lock()
            .expect("test mutex must not be poisoned")
            .expect("the caller source must price the model");
        assert!(
            (recorded - 0.02).abs() < 1e-12,
            "expected 0.02 from the source, got {recorded}"
        );
    }

    /// A cache hit must not be priced: its stored usage came from a provider
    /// call that was already recorded, and the hit itself cost nothing.
    #[tokio::test]
    async fn cost_tracking_does_not_price_a_cache_hit() {
        use crate::tower::cache::{CacheBackend, CacheConfig, CacheLayer, CacheStateLayer};

        let capture = CostFieldCapture::default();
        let _subscriber_guard = tracing::subscriber::set_default(CostFieldSubscriber::new(capture.clone()));

        let cache = CacheLayer::new(CacheConfig {
            max_entries: 10,
            ttl: std::time::Duration::from_secs(60),
            backend: CacheBackend::Memory,
        });
        let inner = LlmService::new(PricedMockClient { model: "gpt-4".into() });
        let mut svc = CacheStateLayer.layer(CostTrackingLayer.layer(cache.layer(inner)));

        let span = tracing::info_span!("gen_ai", "gen_ai.usage.cost" = tracing::field::Empty);
        let _span_guard = span.enter();

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("the miss should succeed");
        assert!(
            capture.0.lock().expect("test mutex must not be poisoned").is_some(),
            "the provider miss must be priced"
        );

        *capture.0.lock().expect("test mutex must not be poisoned") = None;
        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("the hit should succeed");
        assert_eq!(
            *capture.0.lock().expect("test mutex must not be poisoned"),
            None,
            "a cache hit must not record a cost",
        );
    }
}
