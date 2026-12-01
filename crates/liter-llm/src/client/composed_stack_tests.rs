//! Building a [`ManagedClient`] from a caller-composed Tower stack: the stack's
//! layers see the typed calls and a layer's error reaches the caller unchanged.

use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::StreamExt;
use serial_test::serial;
use tower::{Layer, Service};

use crate::client::{ClientConfigBuilder, DefaultClient, LlmClient, managed::ManagedClient};
use crate::error::{LiterLlmError, Result};
use crate::http::transport::{HttpTransport, TransportBody, TransportError, TransportFuture, TransportResponse};
use crate::provider::{OutboundPolicy, set_outbound_policy};
use crate::tower::{LlmRequest, LlmResponse, LlmService};
use crate::types::{ChatCompletionRequest, Message, UserContent, UserMessage};

/// Records, per request, the layers that saw it.
#[derive(Clone, Default)]
struct VisitLog(Arc<Mutex<Vec<&'static str>>>);

/// Appends its name to a shared log before delegating to the inner service.
#[derive(Clone)]
struct RecordingLayer {
    name: &'static str,
    log: VisitLog,
}

impl<S> Layer<S> for RecordingLayer {
    type Service = RecordingService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RecordingService {
            name: self.name,
            log: self.log.clone(),
            inner,
        }
    }
}

#[derive(Clone)]
struct RecordingService<S> {
    name: &'static str,
    log: VisitLog,
    inner: S,
}

impl<S> Service<LlmRequest> for RecordingService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError>,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        self.log.0.lock().expect("visit log").push(self.name);
        self.inner.call(req)
    }
}

/// Rejects every request with a fixed error, standing in for a caller layer
/// that refuses a call before it reaches the provider.
#[derive(Clone)]
struct RejectingLayer {
    message: &'static str,
}

impl<S> Layer<S> for RejectingLayer {
    type Service = RejectingService;

    fn layer(&self, _inner: S) -> Self::Service {
        RejectingService { message: self.message }
    }
}

#[derive(Clone)]
struct RejectingService {
    message: &'static str,
}

impl Service<LlmRequest> for RejectingService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = std::future::Ready<Result<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        std::future::ready(Err(LiterLlmError::RateLimited {
            message: self.message.into(),
            retry_after: None,
            upstream: None,
        }))
    }
}

const CHAT_REPLY: &str = r#"{"id":"chatcmpl-managed","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello from the mock"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;

const STREAM_REPLY: &str = concat!(
    "data: {\"id\":\"chatcmpl-managed\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,",
    "\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Mocked\"},",
    "\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-managed\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,",
    "\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

/// Answers chat and stream calls without a socket.
struct MockTransport;

impl HttpTransport for MockTransport {
    fn execute<'a>(
        &'a self,
        request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        Box::pin(async move {
            let streaming = std::str::from_utf8(request.body()).is_ok_and(|body| body.contains("\"stream\":true"));
            let reply = if streaming { STREAM_REPLY } else { CHAT_REPLY };
            Ok(::http::Response::new(TransportBody::from_bytes(Bytes::from_static(
                reply.as_bytes(),
            ))))
        })
    }
}

fn client_with_mock_provider() -> DefaultClient {
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .http_transport(Arc::new(MockTransport))
        .build();
    DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction")
}

fn chat_request() -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: "gpt-4o-mini".into(),
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Hi".into()),
            name: None,
        })],
        ..Default::default()
    }
}

async fn streamed_content(client: &ManagedClient) -> String {
    let mut stream = client.chat_stream(chat_request()).await.expect("chat stream");
    let mut content = String::new();
    while let Some(item) = stream.next().await {
        for choice in item.expect("stream chunk").choices {
            if let Some(delta) = choice.delta.content {
                content.push_str(&delta);
            }
        }
    }
    content
}

/// A caller-composed stack serves both a chat call and a stream call, and
/// every layer sees both, outermost first.
#[tokio::test]
#[serial(outbound_policy)]
async fn from_parts_routes_chat_and_stream_through_the_caller_stack() {
    set_outbound_policy(OutboundPolicy::Off);
    let log = VisitLog::default();
    let layer = |name| RecordingLayer { name, log: log.clone() };
    let inner = client_with_mock_provider();
    let stack = tower::ServiceBuilder::new()
        .layer(layer("outer"))
        .layer(layer("middle"))
        .layer(layer("inner"))
        .service(LlmService::new(inner.clone()));
    let client = ManagedClient::from_parts(inner, stack);

    let reply = client
        .chat(chat_request())
        .await
        .expect("the composed stack serves chat");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));
    assert_eq!(streamed_content(&client).await, "Mocked");

    assert_eq!(
        *log.0.lock().expect("visit log"),
        ["outer", "middle", "inner", "outer", "middle", "inner"],
        "both calls must traverse every layer, outermost first"
    );
}

/// The default stack that `ManagedClient::new` builds from a config still
/// serves chat through the same typed surface.
#[tokio::test]
#[serial(outbound_policy)]
async fn default_stack_serves_chat_as_before() {
    use crate::tower::CacheConfig;

    set_outbound_policy(OutboundPolicy::Off);
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .http_transport(Arc::new(MockTransport))
        .cache(CacheConfig::default())
        .build();
    let client = ManagedClient::new(config, Some("gpt-4o-mini")).expect("should build");
    assert!(client.has_middleware(), "a cache config must build the default stack");

    let reply = client
        .chat(chat_request())
        .await
        .expect("the default stack serves chat");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));
}

/// An error returned by a caller layer reaches the caller unchanged.
#[tokio::test]
async fn from_parts_propagates_a_caller_layer_error_unchanged() {
    let inner = client_with_mock_provider();
    let stack = tower::ServiceBuilder::new()
        .layer(RejectingLayer {
            message: "rejected by the caller layer",
        })
        .service(LlmService::new(inner.clone()));
    let client = ManagedClient::from_parts(inner, stack);

    let error = client
        .chat(chat_request())
        .await
        .expect_err("the caller layer rejects the call");
    match error {
        LiterLlmError::RateLimited {
            message, retry_after, ..
        } => {
            assert_eq!(message, "rejected by the caller layer");
            assert!(retry_after.is_none(), "the layer's error must not be rewritten");
        }
        other => panic!("expected the layer's RateLimited error unchanged, got {other:?}"),
    }
}
