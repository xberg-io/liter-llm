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
