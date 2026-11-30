use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};

use liter_llm::client::BoxStream;
use liter_llm::types::{ChatCompletionChunk, Usage};

use super::*;

/// A finite chunk stream, so tests can consume a `ChatStream` to its end.
struct ChunkStream(VecDeque<ChatCompletionChunk>);

impl futures_util::Stream for ChunkStream {
    type Item = LlmResult<ChatCompletionChunk>;
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.pop_front().map(Ok))
    }
}

fn chunk(usage: Option<Usage>) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: "chunk".into(),
        object: "chat.completion.chunk".into(),
        created: 0,
        model: "gpt-4o".into(),
        choices: vec![],
        usage,
        system_fingerprint: None,
        service_tier: None,
    }
}

fn usage(prompt_tokens: u64, completion_tokens: u64) -> Usage {
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens + completion_tokens,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    }
}

/// Inner service that answers every call with a two-chunk stream whose
/// last chunk carries `usage`.
struct StreamingUsageService {
    usage: Option<Usage>,
}

impl Service<LlmRequest> for StreamingUsageService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, LlmResult<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<LlmResult<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        let chunks = VecDeque::from([chunk(None), chunk(self.usage.clone())]);
        Box::pin(async move {
            let stream: BoxStream<'static, LlmResult<ChatCompletionChunk>> = Box::pin(ChunkStream(chunks));
            Ok(LlmResponse::ChatStream(stream))
        })
    }
}

/// Regression for the "streaming bypasses per-key tpm accounting" bug:
/// `LlmResponse::usage()` is always `None` for `ChatStream`, so a naive
/// post-response check never sees a streamed call's token count and a
/// tpm-limited key could stream unlimited tokens. The final usage chunk
/// must advance the key's window once the stream ends.
#[tokio::test]
async fn tpm_limit_counts_tokens_from_streamed_response() {
    use futures_util::StreamExt as _;

    let tenant = TenantId::from("vk-a");
    let limits = limits_map(&[(
        "vk-a",
        KeyLimits {
            rpm: None,
            tpm: Some(50),
        },
    )]);
    let layer = KeyLimitLayer::new(limits);
    let mut svc = layer.layer(StreamingUsageService {
        usage: Some(usage(30, 20)),
    });

    let resp = svc
        .call(chat_request("gpt-4o").with_tenant_id(tenant.clone()))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };
    while stream.next().await.is_some() {}

    let recorded = layer
        .state
        .get(&tenant)
        .expect("the request must have created the key's window")
        .token_count;
    assert_eq!(recorded, 50, "the final usage chunk must advance the key's token count");

    // The window is now at exactly its 50-token limit, so the next call must be rejected.
    let rejected = svc.call(chat_request("gpt-4o").with_tenant_id(tenant)).await;
    assert!(
        matches!(rejected, Err(LiterLlmError::RateLimited { .. })),
        "tpm=50 must reject the next request once the streamed call's tokens are recorded, got: {rejected:?}"
    );
}

/// A provider stream whose chunks arrive only when the test sends them and
/// that signals when the observer finally drops it.
struct SignalingChannelStream {
    receiver: tokio::sync::mpsc::UnboundedReceiver<LlmResult<ChatCompletionChunk>>,
    ended: Arc<AtomicBool>,
}

impl futures_util::Stream for SignalingChannelStream {
    type Item = LlmResult<ChatCompletionChunk>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl Drop for SignalingChannelStream {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

/// Inner service that hands its receiver to the caller as a `ChatStream`,
/// so the test can feed chunks one at a time.
struct ChannelService {
    receiver: Option<tokio::sync::mpsc::UnboundedReceiver<LlmResult<ChatCompletionChunk>>>,
    ended: Arc<AtomicBool>,
}

impl Service<LlmRequest> for ChannelService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, LlmResult<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<LlmResult<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        let receiver = self.receiver.take().expect("the service is called once per test");
        let ended = Arc::clone(&self.ended);
        Box::pin(async move {
            Ok(LlmResponse::ChatStream(Box::pin(SignalingChannelStream {
                receiver,
                ended,
            })))
        })
    }
}

/// A stream dropped before its usage chunk must record nothing and must
/// not panic. `observe_stream_usage` settles with `None` when the stream
/// ends without usage, and the abandoned stream's drain keeps the provider
/// response alive without charging the key.
#[tokio::test]
async fn dropped_stream_without_usage_chunk_records_nothing() {
    use futures_util::StreamExt as _;

    let tenant = TenantId::from("vk-a");
    let limits = limits_map(&[(
        "vk-a",
        KeyLimits {
            rpm: None,
            tpm: Some(50),
        },
    )]);
    let layer = KeyLimitLayer::new(limits);

    let (provider, receiver) = tokio::sync::mpsc::unbounded_channel();
    let ended = Arc::new(AtomicBool::new(false));
    let mut svc = layer.layer(ChannelService {
        receiver: Some(receiver),
        ended: Arc::clone(&ended),
    });

    let resp = svc
        .call(chat_request("gpt-4o").with_tenant_id(tenant.clone()))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };

    provider
        .send(Ok(chunk(None)))
        .expect("the first chunk must be accepted");
    assert!(stream.next().await.is_some(), "the first chunk must reach the caller");
    drop(stream);

    // ~keep Without the observer the receiver died with the response, so this
    // ~keep send fails; the drop drain now owns the abandoned stream.
    provider
        .send(Ok(chunk(None)))
        .expect("the abandoned stream must still be drained");
    drop(provider);

    // ~keep The observer drops the inner stream only after its completion
    // ~keep callback ran, so `ended` also proves the `None` path finished.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !ended.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the drain task must end");

    let recorded = layer
        .state
        .get(&tenant)
        .expect("the request must have created the key's window")
        .token_count;
    assert_eq!(recorded, 0, "a stream without a usage chunk must record no tokens");
}
