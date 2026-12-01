//! Unit tests for the tower middleware integration.
//!
//! These tests use a mock [`LlmClient`] to avoid real HTTP calls.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tower::Service;

use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;

use crate::client::{BoxFuture, BoxStream, LlmClient};
use crate::error::{LiterLlmError, Result};
use crate::tower::fallback::FallbackLayer;
use crate::tower::service::LlmService;
use crate::tower::tracing::TracingLayer;
use crate::tower::types::{LlmRequest, LlmResponse};
use crate::types::audio::{CreateSpeechRequest, CreateTranscriptionRequest, TranscriptionResponse};
use crate::types::image::{CreateImageRequest, ImagesResponse};
use crate::types::moderation::{ModerationRequest, ModerationResponse};
use crate::types::ocr::{OcrRequest, OcrResponse};
use crate::types::rerank::{RerankRequest, RerankResponse};
use crate::types::search::{SearchRequest, SearchResponse};
use crate::types::{
    AssistantMessage, ChatCompletionRequest, ChatCompletionResponse, Choice, EmbeddingInput, EmbeddingObject,
    EmbeddingRequest, EmbeddingResponse, FinishReason, Message, ModelsListResponse, SystemMessage, Usage,
};
use tower::Layer;

/// A stream that yields no items.
struct EmptyStream;

impl Stream for EmptyStream {
    type Item = Result<crate::types::ChatCompletionChunk>;
    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }
}

/// A synchronous mock client.  All methods return configurable canned
/// responses or errors.
///
/// The inner state is wrapped in `Arc` so the struct can be cheaply cloned
/// (required by [`FallbackLayer`] which requires `F: Clone`).
#[derive(Clone)]
struct MockClient {
    /// Shared inner state.
    inner: Arc<MockClientInner>,
}

struct MockClientInner {
    /// When set, `chat` returns this error instead of the canned response.
    chat_error: Option<LiterLlmErrorKind>,
    /// Number of times `chat` has been called.
    call_count: AtomicUsize,
}

/// A serializable subset of [`LiterLlmError`] variants used in tests.
/// `LiterLlmError` is not `Clone`, so we store an enum of the variants we care about.
enum LiterLlmErrorKind {
    RateLimited { message: String },
    ServiceUnavailable { message: String },
    Timeout,
    Authentication { message: String },
}

impl LiterLlmErrorKind {
    fn to_error(&self) -> LiterLlmError {
        match self {
            Self::RateLimited { message } => LiterLlmError::RateLimited {
                message: message.clone(),
                retry_after: None,
                upstream: None,
            },
            Self::ServiceUnavailable { message } => LiterLlmError::ServiceUnavailable {
                message: message.clone(),
                status: 503,
                retry_after: None,
                upstream: None,
            },
            Self::Timeout => LiterLlmError::Timeout,
            Self::Authentication { message } => LiterLlmError::BadRequest {
                message: message.clone(),
                status: 400,
                upstream: None,
            },
        }
    }
}

impl MockClient {
    fn ok() -> Self {
        Self {
            inner: Arc::new(MockClientInner {
                chat_error: None,
                call_count: AtomicUsize::new(0),
            }),
        }
    }

    fn failing_rate_limited() -> Self {
        Self {
            inner: Arc::new(MockClientInner {
                chat_error: Some(LiterLlmErrorKind::RateLimited {
                    message: "too many requests".into(),
                }),
                call_count: AtomicUsize::new(0),
            }),
        }
    }

    fn failing_service_unavailable() -> Self {
        Self {
            inner: Arc::new(MockClientInner {
                chat_error: Some(LiterLlmErrorKind::ServiceUnavailable { message: "503".into() }),
                call_count: AtomicUsize::new(0),
            }),
        }
    }

    fn failing_auth() -> Self {
        Self {
            inner: Arc::new(MockClientInner {
                chat_error: Some(LiterLlmErrorKind::Authentication {
                    message: "invalid key".into(),
                }),
                call_count: AtomicUsize::new(0),
            }),
        }
    }

    fn failing_timeout() -> Self {
        Self {
            inner: Arc::new(MockClientInner {
                chat_error: Some(LiterLlmErrorKind::Timeout),
                call_count: AtomicUsize::new(0),
            }),
        }
    }
}

fn make_chat_response(model: &str) -> ChatCompletionResponse {
    ChatCompletionResponse {
        id: "test-id".into(),
        object: "chat.completion".into(),
        created: 0,
        model: model.into(),
        choices: vec![Choice {
            index: 0,
            message: AssistantMessage {
                content: Some("Hello!".into()),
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

impl LlmClient for MockClient {
    fn chat(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
        self.inner.call_count.fetch_add(1, Ordering::SeqCst);
        let result = match &self.inner.chat_error {
            Some(kind) => Err(kind.to_error()),
            None => Ok(make_chat_response(&req.model)),
        };
        Box::pin(async move { result })
    }

    fn chat_stream(
        &self,
        _req: ChatCompletionRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<crate::types::ChatCompletionChunk>>>> {
        Box::pin(async move {
            let stream: BoxStream<'static, Result<crate::types::ChatCompletionChunk>> = Box::pin(EmptyStream);
            Ok(stream)
        })
    }

    fn embed(&self, req: EmbeddingRequest) -> BoxFuture<'_, Result<EmbeddingResponse>> {
        let resp = EmbeddingResponse {
            object: "list".into(),
            data: vec![EmbeddingObject {
                object: "embedding".into(),
                embedding: vec![0.1, 0.2, 0.3],
                index: 0,
            }],
            model: req.model.clone(),
            usage: Some(Usage {
                prompt_tokens: 4,
                completion_tokens: 0,
                total_tokens: 4,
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

#[tokio::test]
async fn service_chat_returns_correct_response() {
    let mut svc = LlmService::new(MockClient::ok());
    let resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");
    match resp {
        LlmResponse::Chat(r) => assert_eq!(r.model, "gpt-4"),
        other => panic!("expected Chat response, got {:?}", std::mem::discriminant(&other)),
    }
}

#[tokio::test]
async fn service_embed_returns_embedding_response() {
    let mut svc = LlmService::new(MockClient::ok());
    let req = EmbeddingRequest {
        model: "text-embedding-3-small".into(),
        input: EmbeddingInput::Single("hello world".into()),
        encoding_format: None,
        dimensions: None,
        user: None,
        extra_body: None,
    };
    let resp = svc
        .call(LlmRequest::Embed(req))
        .await
        .expect("service call should not fail");
    match resp {
        LlmResponse::Embed(r) => assert_eq!(r.model, "text-embedding-3-small"),
        other => panic!("expected Embed response, got {:?}", std::mem::discriminant(&other)),
    }
}

#[tokio::test]
async fn service_list_models_returns_model_list() {
    let mut svc = LlmService::new(MockClient::ok());
    let resp = svc
        .call(LlmRequest::ListModels())
        .await
        .expect("service call should not fail");
    assert!(matches!(resp, LlmResponse::ListModels(_)));
}

#[tokio::test]
async fn service_propagates_client_error() {
    let mut svc = LlmService::new(MockClient::failing_auth());
    let err = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await.unwrap_err();
    assert!(matches!(
        err,
        LiterLlmError::BadRequest { .. } | LiterLlmError::Authentication { .. }
    ));
}

#[tokio::test]
async fn tracing_layer_passes_through_success() {
    let inner = LlmService::new(MockClient::ok());
    let mut svc = TracingLayer.layer(inner);
    let resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4o")))
        .await
        .expect("service call should not fail");
    assert!(matches!(resp, LlmResponse::Chat(_)));
}

#[tokio::test]
async fn tracing_layer_propagates_error() {
    let inner = LlmService::new(MockClient::failing_timeout());
    let mut svc = TracingLayer.layer(inner);
    let err = svc.call(LlmRequest::Chat(chat_req("gpt-4o"))).await.unwrap_err();
    assert!(matches!(err, LiterLlmError::Timeout));
}

#[tokio::test]
async fn fallback_not_triggered_on_success() {
    let primary = LlmService::new(MockClient::ok());
    let fallback = LlmService::new(MockClient::ok());

    let mut svc = FallbackLayer::new(fallback).layer(primary);
    let resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");
    assert!(matches!(resp, LlmResponse::Chat(_)));
}

#[tokio::test]
async fn fallback_triggered_on_rate_limit() {
    let primary = LlmService::new(MockClient::failing_rate_limited());
    let fallback = LlmService::new(MockClient::ok());

    let mut svc = FallbackLayer::new(fallback).layer(primary);
    let resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");
    assert!(matches!(resp, LlmResponse::Chat(_)));
}

#[tokio::test]
async fn fallback_triggered_on_service_unavailable() {
    let primary = LlmService::new(MockClient::failing_service_unavailable());
    let fallback = LlmService::new(MockClient::ok());

    let mut svc = FallbackLayer::new(fallback).layer(primary);
    let resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");
    assert!(matches!(resp, LlmResponse::Chat(_)));
}

#[tokio::test]
async fn fallback_not_triggered_on_auth_error() {
    let primary = LlmService::new(MockClient::failing_auth());
    let fallback = LlmService::new(MockClient::ok());

    let mut svc = FallbackLayer::new(fallback).layer(primary);
    let result = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
    assert!(result.is_err(), "expected auth error to propagate, not fall back");
}

#[test]
fn request_type_labels() {
    assert_eq!(LlmRequest::Chat(chat_req("m")).request_type(), "chat");
    assert_eq!(LlmRequest::ChatStream(chat_req("m")).request_type(), "chat_stream");
    assert_eq!(
        LlmRequest::Embed(EmbeddingRequest {
            model: "e".into(),
            input: EmbeddingInput::Single("x".into()),
            encoding_format: None,
            dimensions: None,
            user: None,
            extra_body: None,
        })
        .request_type(),
        "embeddings"
    );
    assert_eq!(LlmRequest::ListModels().request_type(), "list_models");
}

#[test]
fn operation_name_labels() {
    assert_eq!(LlmRequest::Chat(chat_req("m")).operation_name(), "chat");
    assert_eq!(LlmRequest::ChatStream(chat_req("m")).operation_name(), "chat");
    assert_eq!(
        LlmRequest::Embed(EmbeddingRequest {
            model: "e".into(),
            input: EmbeddingInput::Single("x".into()),
            encoding_format: None,
            dimensions: None,
            user: None,
            extra_body: None,
        })
        .operation_name(),
        "embeddings"
    );
    assert_eq!(LlmRequest::ListModels().operation_name(), "list_models");
}

#[test]
fn request_model_returns_none_for_list_models() {
    assert!(LlmRequest::ListModels().model().is_none());
}

use crate::tower::router::{Router, RoutingStrategy};

/// Build a `Router` over three mock `LlmService` instances and return
/// a handle to each service's shared call counter so tests can inspect
/// how many times each was called.
fn make_round_robin_router() -> (Router<LlmService<MockClient>>, [Arc<MockClientInner>; 3]) {
    let clients = [MockClient::ok(), MockClient::ok(), MockClient::ok()];
    let counters = [
        Arc::clone(&clients[0].inner),
        Arc::clone(&clients[1].inner),
        Arc::clone(&clients[2].inner),
    ];
    let deployments: Vec<_> = clients.into_iter().map(LlmService::new).collect();
    (
        Router::new(deployments, RoutingStrategy::RoundRobin).expect("non-empty deployments"),
        counters,
    )
}

#[tokio::test]
async fn router_round_robin_distributes_across_deployments() {
    let (mut router, counters) = make_round_robin_router();

    for _ in 0..6 {
        router
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("service call should not fail");
    }

    assert_eq!(
        counters[0].call_count.load(Ordering::SeqCst),
        2,
        "deployment 0 should receive 2 calls"
    );
    assert_eq!(
        counters[1].call_count.load(Ordering::SeqCst),
        2,
        "deployment 1 should receive 2 calls"
    );
    assert_eq!(
        counters[2].call_count.load(Ordering::SeqCst),
        2,
        "deployment 2 should receive 2 calls"
    );
}

#[tokio::test]
async fn router_fallback_tries_next_on_transient_error_then_succeeds() {
    let deployments: Vec<LlmService<MockClient>> = vec![
        LlmService::new(MockClient::failing_rate_limited()),
        LlmService::new(MockClient::failing_service_unavailable()),
        LlmService::new(MockClient::ok()),
    ];
    let third_counter = Arc::clone(&deployments[2].inner().inner);

    let mut router = Router::new(deployments, RoutingStrategy::Fallback).expect("non-empty deployments");
    let resp = router
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");

    assert!(
        matches!(resp, LlmResponse::Chat(_)),
        "expected successful Chat response from third deployment"
    );
    assert_eq!(
        third_counter.call_count.load(Ordering::SeqCst),
        1,
        "third deployment should have been called exactly once"
    );
}

#[tokio::test]
async fn router_fallback_stops_on_non_transient_error() {
    let ok_client = MockClient::ok();
    let ok_counter = Arc::clone(&ok_client.inner);

    let deployments: Vec<LlmService<MockClient>> =
        vec![LlmService::new(MockClient::failing_auth()), LlmService::new(ok_client)];

    let mut router = Router::new(deployments, RoutingStrategy::Fallback).expect("non-empty deployments");
    let result = router.call(LlmRequest::Chat(chat_req("gpt-4"))).await;

    assert!(result.is_err(), "expected non-transient error to propagate immediately");
    assert_eq!(
        ok_counter.call_count.load(Ordering::SeqCst),
        0,
        "second deployment must not be called after a non-transient error"
    );
}

/// Guards against a tower layer regressing to a cost path that ignores
/// cache-write pricing: every USD computation under `src/tower` must call
/// `cost::usage_cost` or its per-client `cost::usage_cost_with_source` variant.
///
/// The needles are `concat!`-built so this test's own source does not count as
/// a match. Comment lines are skipped so documentation links do not trip it.
#[test]
fn tower_cost_paths_route_through_the_shared_helper() {
    fn collect_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let entries = std::fs::read_dir(dir).expect("tower sources must be readable");
        for entry in entries {
            let path = entry.expect("directory entry must be readable").path();
            if path.is_dir() {
                collect_sources(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                out.push(path);
            }
        }
    }

    let forbidden = concat!("completion", "_cost");
    let required = concat!("usage", "_cost");
    let expected_sites = [
        "tower/cost.rs",
        "tower/hooks.rs",
        "tower/budget.rs",
        "tower/budget/ledger_service.rs",
        "tower/rate_limit/mod.rs",
        "tower/router.rs",
    ];

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tower");
    let mut sources = Vec::new();
    collect_sources(&root, &mut sources);
    assert!(!sources.is_empty(), "source scan must examine at least one file");

    let mut direct_calls = Vec::new();
    let mut usage_cost_files = Vec::new();
    for path in &sources {
        let source = std::fs::read_to_string(path).expect("tower source must be readable");
        let mut calls_usage_cost = false;
        for (index, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            if code.contains(forbidden) {
                direct_calls.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
            }
            calls_usage_cost |= code.contains(required);
        }
        if calls_usage_cost {
            usage_cost_files.push(path.clone());
        }
    }

    assert!(
        direct_calls.is_empty(),
        "tower cost paths must call cost::usage_cost only; direct price helpers found:\n{}",
        direct_calls.join("\n")
    );

    let missing: Vec<&str> = expected_sites
        .iter()
        .copied()
        .filter(|site| {
            !usage_cost_files
                .iter()
                .any(|path| path.ends_with(std::path::Path::new(site)))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "these tower cost sites do not call cost::usage_cost: {missing:?}"
    );
}

#[test]
fn options_travel_on_the_request_and_the_idempotency_key_keeps_its_slot() {
    use crate::CallOptions;

    let request = LlmRequest::Chat(chat_req("gpt-4"))
        .with_options(
            CallOptions::new()
                .with_header("x-call", "1")
                .with_idempotency_key("req-1"),
        )
        .with_options(CallOptions::new().with_header("x-later", "2"));

    assert_eq!(request.idempotency_key.as_deref(), Some("req-1"));
    let options = request.options().expect("the later options replace the first set");
    assert_eq!(options.headers(), [("x-later".to_owned(), "2".to_owned())]);
    assert_eq!(
        options.idempotency_key(),
        None,
        "the key must not be stored twice; it lives in idempotency_key"
    );
}
