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
mod tests;
