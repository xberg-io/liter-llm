//! Shared test helpers for tower middleware tests.
//!
//! This module provides a [`MockClient`] and helper functions used across
//! multiple middleware test modules.
#![allow(dead_code)]

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;

use crate::client::{BoxFuture, BoxStream, LlmClient};
use crate::error::{LiterLlmError, Result};
use crate::types::audio::{CreateSpeechRequest, CreateTranscriptionRequest, TranscriptionResponse};
use crate::types::image::{CreateImageRequest, ImagesResponse};
use crate::types::moderation::{ModerationRequest, ModerationResponse};
use crate::types::ocr::{OcrRequest, OcrResponse};
use crate::types::rerank::{RerankRequest, RerankResponse};
use crate::types::search::{SearchRequest, SearchResponse};
use crate::types::{
    AssistantMessage, ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, Choice, EmbeddingObject,
    EmbeddingRequest, EmbeddingResponse, FinishReason, Message, ModelsListResponse, PromptTokensDetails, StreamChoice,
    StreamDelta, SystemMessage, Usage,
};

/// A stream that yields no items.
pub struct EmptyStream;

impl Stream for EmptyStream {
    type Item = Result<ChatCompletionChunk>;
    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }
}

/// A stream that yields a fixed sequence of chunks then ends.
pub struct VecStream {
    /// Chunks to yield, in order.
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
/// delegates to an inner [`MockClient`].
#[derive(Clone)]
pub struct StreamingClient {
    inner: MockClient,
    usage: Usage,
}

impl StreamingClient {
    /// Build a streaming client that reports `usage` on its final chunk.
    pub fn new(usage: Usage) -> Self {
        Self {
            inner: MockClient::ok(),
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

    fn chat_with(
        &self,
        req: ChatCompletionRequest,
        _options: crate::CallOptions,
    ) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
        self.chat(req)
    }

    fn chat_stream_with(
        &self,
        req: ChatCompletionRequest,
        _options: crate::CallOptions,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
        self.chat_stream(req)
    }

    fn embed_with(
        &self,
        req: EmbeddingRequest,
        _options: crate::CallOptions,
    ) -> BoxFuture<'_, Result<EmbeddingResponse>> {
        self.embed(req)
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

/// A serializable subset of [`LiterLlmError`] variants used in tests.
/// `LiterLlmError` is not `Clone`, so we store an enum of the variants we care about.
pub enum LiterLlmErrorKind {
    RateLimited {
        message: String,
        retry_after: Option<Duration>,
    },
    ServiceUnavailable {
        message: String,
    },
    Timeout,
    Authentication {
        message: String,
    },
}

impl LiterLlmErrorKind {
    pub fn to_error(&self) -> LiterLlmError {
        match self {
            Self::RateLimited { message, retry_after } => LiterLlmError::RateLimited {
                message: message.clone(),
                retry_after: *retry_after,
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

/// A synchronous mock client. All methods return configurable canned
/// responses or errors.
#[derive(Clone)]
pub struct MockClient {
    /// When set, `chat` returns this error instead of the canned response.
    chat_error: Option<Arc<LiterLlmErrorKind>>,
    /// When set, `chat_stream` yields this error as its only item.
    stream_error: Option<Arc<LiterLlmErrorKind>>,
    /// Number of times `chat` / `chat_stream` has been called.
    pub call_count: Arc<AtomicUsize>,
}

/// Pricing source that prices exactly `"internal-model"`, which the catalog
/// does not know, at $0.001 per input token and $0.002 per output token.
///
/// A layer test that sees a recorded cost for this model proves the layer
/// consulted the client's source instead of the catalog.
pub struct InternalModelPricingSource;

impl crate::cost::PricingSource for InternalModelPricingSource {
    fn price(&self, model: &str) -> Option<crate::cost::ModelPricing> {
        (model == "internal-model").then(|| crate::cost::ModelPricing {
            input_cost_per_token: 1e-3,
            output_cost_per_token: 2e-3,
            ..Default::default()
        })
    }
}

pub fn make_chat_response(model: &str) -> ChatCompletionResponse {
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

impl MockClient {
    fn new_with_error(error: Option<LiterLlmErrorKind>) -> Self {
        Self {
            chat_error: error.map(Arc::new),
            stream_error: None,
            call_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn ok() -> Self {
        Self::new_with_error(None)
    }

    pub fn failing_rate_limited() -> Self {
        Self::new_with_error(Some(LiterLlmErrorKind::RateLimited {
            message: "too many requests".into(),
            retry_after: None,
        }))
    }

    /// A 429 that carries the provider's `Retry-After`.
    pub fn failing_rate_limited_for(retry_after: Duration) -> Self {
        Self::new_with_error(Some(LiterLlmErrorKind::RateLimited {
            message: "too many requests".into(),
            retry_after: Some(retry_after),
        }))
    }

    /// A streaming call that fails inside the stream with the provider's
    /// `Retry-After`, as a mid-stream rate-limit event does.
    pub fn failing_stream_rate_limited_for(retry_after: Duration) -> Self {
        let kind = LiterLlmErrorKind::RateLimited {
            message: "too many requests".into(),
            retry_after: Some(retry_after),
        };
        Self {
            chat_error: None,
            stream_error: Some(Arc::new(kind)),
            call_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn failing_service_unavailable() -> Self {
        Self::new_with_error(Some(LiterLlmErrorKind::ServiceUnavailable { message: "503".into() }))
    }

    pub fn failing_auth() -> Self {
        Self::new_with_error(Some(LiterLlmErrorKind::Authentication {
            message: "invalid key".into(),
        }))
    }

    pub fn failing_timeout() -> Self {
        Self::new_with_error(Some(LiterLlmErrorKind::Timeout))
    }
}

impl LlmClient for MockClient {
    fn chat(&self, req: ChatCompletionRequest) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        let result = match &self.chat_error {
            Some(kind) => Err(kind.to_error()),
            None => Ok(make_chat_response(&req.model)),
        };
        Box::pin(async move { result })
    }

    fn chat_stream(
        &self,
        _req: ChatCompletionRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        let stream_error = self.stream_error.clone();
        Box::pin(async move {
            let stream: BoxStream<'static, Result<ChatCompletionChunk>> = match stream_error {
                Some(kind) => Box::pin(VecStream {
                    items: std::collections::VecDeque::from([Err(kind.to_error())]),
                }),
                None => Box::pin(EmptyStream),
            };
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

    fn chat_with(
        &self,
        req: ChatCompletionRequest,
        _options: crate::CallOptions,
    ) -> BoxFuture<'_, Result<ChatCompletionResponse>> {
        self.chat(req)
    }

    fn chat_stream_with(
        &self,
        req: ChatCompletionRequest,
        _options: crate::CallOptions,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatCompletionChunk>>>> {
        self.chat_stream(req)
    }

    fn embed_with(
        &self,
        req: EmbeddingRequest,
        _options: crate::CallOptions,
    ) -> BoxFuture<'_, Result<EmbeddingResponse>> {
        self.embed(req)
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

/// Build a [`ChatCompletionRequest`] with the given model name.
pub fn chat_req(model: &str) -> ChatCompletionRequest {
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

/// A model of the pinned test catalog (`cost/test_catalog.json`) with distinct
/// cache-read and cache-write rates.
pub const CACHE_PRICED_MODEL: &str = "claude-haiku-4-5";

/// One fixed usage that exercises both prompt-cache reads and cache writes, so
/// every tower cost path prices the same non-zero cache-write surcharge.
pub fn cache_priced_usage() -> Usage {
    Usage {
        prompt_tokens: 1_000,
        completion_tokens: 200,
        total_tokens: 1_200,
        prompt_tokens_details: Some(PromptTokensDetails {
            cached_tokens: 300,
            cache_creation_tokens: 100,
            audio_tokens: 0,
        }),
        completion_tokens_details: None,
    }
}

/// USD cost of [`cache_priced_usage`] for [`CACHE_PRICED_MODEL`], from the
/// fixture catalog rates: 600 uncached × $1e-6 + 300 cached × $1e-7 + 100
/// cache-write × $1.25e-6 + 200 output × $5e-6.
pub const CACHE_PRICED_USAGE_COST: f64 = 0.001_755;
