//! Integration tests for `UsageEvent` / `UsageSink` plumbing.
//!
//! Covers:
//! - `VecSink` collecting events
//! - `HooksLayer::with_usage_sink` emitting on success
//! - `HooksLayer::with_usage_sink` emitting on error (timeout)
//! - `MultiUsageSink` fan-out to multiple sinks
//! - `LoggingUsageSink` never returning an error

use std::sync::{Arc, Mutex};

use liter_llm::observability::{
    CacheState, LoggingUsageSink, MultiUsageSink, UsageEvent, UsageEventOutcome, UsageSink, UsageSinkError,
};
use liter_llm::tenant::TenantId;
use liter_llm::tower::types::LlmRequest;
use liter_llm::tower::{HooksLayer, LlmService};

/// In-process sink that collects events for test assertions.
#[derive(Default)]
struct VecSink {
    events: Arc<Mutex<Vec<UsageEvent>>>,
}

impl VecSink {
    fn collected(&self) -> Vec<UsageEvent> {
        self.events.lock().expect("lock poisoned").clone()
    }
}

impl UsageSink for VecSink {
    async fn emit(&self, event: UsageEvent) -> Result<(), UsageSinkError> {
        self.events.lock().expect("lock poisoned").push(event);
        Ok(())
    }
}

/// Wait for the detached sink task to deliver its first event, then return
/// everything collected so far.
async fn wait_for_first_event(sink: &VecSink) -> Vec<UsageEvent> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let events = sink.collected();
            if !events.is_empty() {
                return events;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a usage event must be emitted")
}

mod helpers {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    use futures_core::Stream;

    use liter_llm::client::{BoxFuture, BoxStream, LlmClient};
    use liter_llm::error::{LiterLlmError, Result};
    use liter_llm::types::audio::{CreateSpeechRequest, CreateTranscriptionRequest, TranscriptionResponse};
    use liter_llm::types::image::{CreateImageRequest, ImagesResponse};
    use liter_llm::types::moderation::{ModerationRequest, ModerationResponse};
    use liter_llm::types::ocr::{OcrRequest, OcrResponse};
    use liter_llm::types::rerank::{RerankRequest, RerankResponse};
    use liter_llm::types::search::{SearchRequest, SearchResponse};
    use liter_llm::types::{
        AssistantMessage, ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, Choice, EmbeddingObject,
        EmbeddingRequest, EmbeddingResponse, FinishReason, Message, ModelsListResponse, StreamChoice, StreamDelta,
        SystemMessage, Usage,
    };

    pub struct EmptyStream;
    impl Stream for EmptyStream {
        type Item = Result<ChatCompletionChunk>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(None)
        }
    }

    /// A stream that yields a fixed sequence of chunks then ends.
    pub struct VecStream {
        pub items: std::collections::VecDeque<Result<ChatCompletionChunk>>,
    }

    impl Stream for VecStream {
        type Item = Result<ChatCompletionChunk>;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.items.pop_front())
        }
    }

    /// A client whose `chat_stream` yields one usage-less chunk and then a final
    /// chunk carrying `usage` and a `stop` finish reason; every other method
    /// delegates to an inner [`OkClient`].
    #[derive(Clone)]
    pub struct StreamingClient {
        inner: OkClient,
        usage: Usage,
    }

    impl StreamingClient {
        pub fn new(usage: Usage) -> Self {
            Self {
                inner: OkClient::new(),
                usage,
            }
        }
    }

    impl LlmClient for StreamingClient {
        fn chat(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
            self.inner.chat(req)
        }

        fn chat_stream(
            &self,
            req: ChatCompletionRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
            let usage = self.usage.clone();
            let model = req.model.clone();
            Box::pin(async move {
                let chunk = |usage: Option<Usage>, finish_reason: Option<FinishReason>| {
                    let choices = finish_reason.map_or_else(Vec::new, |finish_reason| {
                        vec![StreamChoice {
                            index: 0,
                            delta: StreamDelta::default(),
                            finish_reason: Some(finish_reason),
                        }]
                    });
                    Ok(ChatCompletionChunk {
                        id: "chunk".into(),
                        object: "chat.completion.chunk".into(),
                        created: 0,
                        model: model.clone(),
                        choices,
                        usage,
                        system_fingerprint: None,
                        service_tier: None,
                    })
                };
                let stream: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(VecStream {
                    items: std::collections::VecDeque::from([
                        chunk(None, None),
                        chunk(Some(usage), Some(FinishReason::Stop)),
                    ]),
                });
                Ok(stream)
            })
        }

        fn embed(&self, req: EmbeddingRequest) -> BoxFuture<'_, Result<EmbeddingResponse>> {
            self.inner.embed(req)
        }

        fn list_models(&self) -> BoxFuture<'_, Result<ModelsListResponse>> {
            self.inner.list_models()
        }

        fn image_generate(&self, req: CreateImageRequest) -> BoxFuture<'_, Result<ImagesResponse>> {
            self.inner.image_generate(req)
        }

        fn speech(&self, req: CreateSpeechRequest) -> BoxFuture<'_, Result<bytes::Bytes>> {
            self.inner.speech(req)
        }

        fn transcribe(&self, req: CreateTranscriptionRequest) -> BoxFuture<'_, Result<TranscriptionResponse>> {
            self.inner.transcribe(req)
        }

        fn moderate(&self, req: ModerationRequest) -> BoxFuture<'_, Result<ModerationResponse>> {
            self.inner.moderate(req)
        }

        fn rerank(&self, req: RerankRequest) -> BoxFuture<'_, Result<RerankResponse>> {
            self.inner.rerank(req)
        }

        fn search(&self, req: SearchRequest) -> BoxFuture<'_, Result<SearchResponse>> {
            self.inner.search(req)
        }

        fn ocr(&self, req: OcrRequest) -> BoxFuture<'_, Result<OcrResponse>> {
            self.inner.ocr(req)
        }
    }

    /// A client that always returns a successful chat response.
    #[derive(Clone)]
    pub struct OkClient {
        pub call_count: Arc<AtomicUsize>,
    }

    impl OkClient {
        pub fn new() -> Self {
            Self {
                call_count: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    fn ok_response(model: &str) -> ChatCompletionResponse {
        ChatCompletionResponse {
            id: "id-1".into(),
            object: "chat.completion".into(),
            created: 0,
            model: model.into(),
            choices: vec![Choice {
                index: 0,
                message: AssistantMessage {
                    content: Some("hello".into()),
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
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            }),
            system_fingerprint: None,
            service_tier: None,
        }
    }

    impl LlmClient for OkClient {
        fn chat(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            let resp = ok_response(&req.model);
            Box::pin(async move { Ok(resp) })
        }
        fn chat_stream(
            &self,
            _req: ChatCompletionRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
            Box::pin(async move { Ok(Box::pin(EmptyStream) as BoxStream<'_, _>) })
        }
        fn embed(&self, req: EmbeddingRequest) -> BoxFuture<'_, Result<EmbeddingResponse>> {
            let resp = EmbeddingResponse {
                object: "list".into(),
                data: vec![EmbeddingObject {
                    object: "embedding".into(),
                    embedding: vec![0.1],
                    index: 0,
                }],
                model: req.model.clone(),
                usage: None,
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

    /// A client that always returns `LiterLlmError::Timeout`.
    #[derive(Clone)]
    pub struct TimeoutClient;

    impl LlmClient for TimeoutClient {
        fn chat(&self, _req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
            Box::pin(async { Err(LiterLlmError::Timeout) })
        }
        fn chat_stream(
            &self,
            _req: ChatCompletionRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
            Box::pin(async move { Ok(Box::pin(EmptyStream) as BoxStream<'_, _>) })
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

    pub fn chat_req(model: &str) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: model.into(),
            messages: vec![Message::System(SystemMessage {
                content: "hi".into(),
                name: None,
                cache_control: None,
            })],
            ..Default::default()
        }
    }
}

use futures_util::StreamExt as _;
use helpers::{OkClient, StreamingClient, TimeoutClient, chat_req};
use liter_llm::tower::types::LlmResponse;
use tower::Layer as _;
use tower::Service as _;

/// VecSink accumulates events correctly.
#[tokio::test]
async fn vec_sink_collects_events() {
    let sink = Arc::new(VecSink::default());

    let mut event = UsageEvent::default();
    event.tenant_id = Some(TenantId::from("acme-corp"));
    event.user_id = None;
    event.api_key_id = None;
    event.request_id = "req-1".into();
    event.model = "gpt-4".into();
    event.provider = "openai".into();
    event.prompt_tokens = 10;
    event.completion_tokens = 5;
    event.cached_tokens = 0;
    event.cache_creation_tokens = 0;
    event.reasoning_tokens = 0;
    event.total_tokens = 15;
    event.cost_usd = rust_decimal::Decimal::ZERO;
    event.cache_state = CacheState::Miss;
    event.effective_model = None;
    event.finish_reason = Some("stop".into());
    event.outcome = UsageEventOutcome::Success;
    event.latency_ms = 42;
    event.metadata = Default::default();
    event.received_at = std::time::SystemTime::now();

    sink.emit(event).await.expect("sink must not error");

    let collected = sink.collected();
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0].tenant_id, Some(TenantId::from("acme-corp")));
    assert_eq!(collected[0].request_id, "req-1");
    assert_eq!(collected[0].outcome, UsageEventOutcome::Success);
}

/// HooksLayer emits a UsageEvent with outcome=Success on the happy path.
#[tokio::test]
async fn hooks_layer_emits_usage_event_on_success() {
    let sink = Arc::new(VecSink::default());
    let inner = LlmService::new(OkClient::new());
    let mut svc = HooksLayer::new(vec![]).with_usage_sink(Arc::clone(&sink)).layer(inner);

    let req = LlmRequest::Chat(chat_req("openai/gpt-4o")).with_tenant_id("t-1");
    svc.call(req).await.expect("should succeed");

    tokio::task::yield_now().await;

    let events = sink.collected();
    assert_eq!(events.len(), 1, "exactly one event per request");

    let ev = &events[0];
    assert_eq!(ev.outcome, UsageEventOutcome::Success);
    assert_eq!(ev.tenant_id, Some(TenantId::from("t-1")));
    assert_eq!(ev.model, "openai/gpt-4o");
    assert_eq!(ev.provider, "openai");
    assert_eq!(ev.prompt_tokens, 10);
    assert_eq!(ev.completion_tokens, 5);
    assert_eq!(ev.total_tokens, 15);
    assert_eq!(ev.cache_state, CacheState::Bypass);
}

/// A streamed chat response reports usage only on its final chunk, so the sink
/// must receive exactly one event once the stream completes, priced from that
/// final usage rather than the zero-usage event previously emitted at stream
/// start.
///
/// Revert line: removing the `ChatStream` wrap in `HooksService`'s success path
/// emits the zero-token event as soon as `call` returns, so `prompt_tokens`,
/// `completion_tokens` and `cost_usd` all stay zero and the assertions fail.
#[tokio::test]
async fn hooks_layer_emits_one_usage_event_when_stream_completes() {
    let sink = Arc::new(VecSink::default());
    let usage = liter_llm::types::Usage {
        prompt_tokens: 42,
        completion_tokens: 7,
        total_tokens: 49,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    let inner = LlmService::new(StreamingClient::new(usage));
    let mut svc = HooksLayer::new(vec![]).with_usage_sink(Arc::clone(&sink)).layer(inner);

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("openai/gpt-4o")))
        .await
        .expect("should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };
    while stream.next().await.is_some() {}

    let events = wait_for_first_event(&sink).await;
    assert_eq!(events.len(), 1, "exactly one event for a completed stream");

    let ev = &events[0];
    assert_eq!(ev.outcome, UsageEventOutcome::Success);
    assert_eq!(ev.prompt_tokens, 42);
    assert_eq!(ev.completion_tokens, 7);
    assert_eq!(ev.total_tokens, 49);
    assert_eq!(ev.finish_reason.as_deref(), Some("stop"));
    assert!(
        ev.cost_usd > rust_decimal::Decimal::ZERO,
        "a priced streamed usage must produce a non-zero cost, got {}",
        ev.cost_usd
    );
}

/// Dropping a stream before it ends must still produce exactly one event, with
/// the existing `Cancelled` outcome rather than a completed or zero event.
///
/// Revert line: disarming the cancellation guard before returning the stream
/// (the pre-fix behaviour) emits a zero-token `Success` event at stream start,
/// so the outcome assertion fails.
#[tokio::test]
async fn dropped_stream_emits_one_cancelled_usage_event() {
    let sink = Arc::new(VecSink::default());
    let usage = liter_llm::types::Usage {
        prompt_tokens: 42,
        completion_tokens: 7,
        total_tokens: 49,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    let inner = LlmService::new(StreamingClient::new(usage));
    let mut svc = HooksLayer::new(vec![]).with_usage_sink(Arc::clone(&sink)).layer(inner);

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("openai/gpt-4o")))
        .await
        .expect("should succeed");
    let LlmResponse::ChatStream(stream) = resp else {
        panic!("expected a ChatStream response");
    };
    drop(stream);

    let _ = wait_for_first_event(&sink).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let events = sink.collected();
    assert_eq!(events.len(), 1, "exactly one event for an abandoned stream");
    assert_eq!(events[0].outcome, UsageEventOutcome::Cancelled);
}

/// HooksLayer emits an event with outcome=TimedOut on the error path.
#[tokio::test]
async fn hooks_layer_emits_usage_event_on_timeout() {
    let sink = Arc::new(VecSink::default());
    let inner = LlmService::new(TimeoutClient);
    let mut svc = HooksLayer::new(vec![]).with_usage_sink(Arc::clone(&sink)).layer(inner);

    let req = LlmRequest::Chat(chat_req("openai/gpt-4o"));
    let err = svc.call(req).await.expect_err("should fail with timeout");
    assert!(matches!(err, liter_llm::LiterLlmError::Timeout));

    tokio::task::yield_now().await;

    let events = sink.collected();
    assert_eq!(events.len(), 1, "one event even on error");
    assert_eq!(events[0].outcome, UsageEventOutcome::TimedOut);
    assert_eq!(events[0].prompt_tokens, 0);
    assert_eq!(events[0].cost_usd, rust_decimal::Decimal::ZERO);
}

/// HooksLayer uses the idempotency key as request_id when one is set.
#[tokio::test]
async fn hooks_layer_uses_idempotency_key_as_request_id() {
    let sink = Arc::new(VecSink::default());
    let inner = LlmService::new(OkClient::new());
    let mut svc = HooksLayer::new(vec![]).with_usage_sink(Arc::clone(&sink)).layer(inner);

    let req = LlmRequest::Chat(chat_req("gpt-4")).with_idempotency_key("my-idem-key");
    svc.call(req).await.expect("should succeed");

    tokio::task::yield_now().await;

    let events = sink.collected();
    assert_eq!(events[0].request_id, "my-idem-key");
}

/// MultiUsageSink fans out to every inner sink.
#[tokio::test]
async fn multi_usage_sink_fans_out() {
    let a = Arc::new(VecSink::default());
    let b = Arc::new(VecSink::default());

    let mut multi = MultiUsageSink::from_sinks(vec![Arc::clone(&a)]);
    multi.push(Arc::clone(&b));

    let mut event = UsageEvent::default();
    event.tenant_id = None;
    event.user_id = None;
    event.api_key_id = None;
    event.request_id = "r".into();
    event.model = "m".into();
    event.provider = "p".into();
    event.prompt_tokens = 0;
    event.completion_tokens = 0;
    event.cached_tokens = 0;
    event.cache_creation_tokens = 0;
    event.reasoning_tokens = 0;
    event.total_tokens = 0;
    event.cost_usd = rust_decimal::Decimal::ZERO;
    event.cache_state = CacheState::Bypass;
    event.effective_model = None;
    event.finish_reason = None;
    event.outcome = UsageEventOutcome::Success;
    event.latency_ms = 0;
    event.metadata = Default::default();
    event.received_at = std::time::SystemTime::now();

    multi.emit(event).await.expect("multi sink must not error");

    assert_eq!(a.collected().len(), 1, "sink a received event");
    assert_eq!(b.collected().len(), 1, "sink b received event");
}

/// LoggingUsageSink never errors.
#[tokio::test]
async fn logging_sink_does_not_error() {
    let sink = LoggingUsageSink;
    let mut event = UsageEvent::default();
    event.tenant_id = None;
    event.user_id = None;
    event.api_key_id = None;
    event.request_id = "x".into();
    event.model = "gpt-4".into();
    event.provider = "openai".into();
    event.prompt_tokens = 1;
    event.completion_tokens = 2;
    event.cached_tokens = 0;
    event.cache_creation_tokens = 0;
    event.reasoning_tokens = 0;
    event.total_tokens = 3;
    event.cost_usd = rust_decimal::Decimal::ZERO;
    event.cache_state = CacheState::Miss;
    event.effective_model = None;
    event.finish_reason = None;
    event.outcome = UsageEventOutcome::Success;
    event.latency_ms = 10;
    event.metadata = Default::default();
    event.received_at = std::time::SystemTime::now();
    sink.emit(event).await.expect("logging sink must not error");
}

/// No usage event is emitted when no sink is attached.
#[tokio::test]
async fn no_sink_attached_does_not_panic() {
    let inner = LlmService::new(OkClient::new());
    let mut svc = HooksLayer::new(vec![]).layer(inner);
    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("should succeed without a sink");
}
