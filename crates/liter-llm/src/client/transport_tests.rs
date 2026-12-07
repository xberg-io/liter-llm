//! Caller-supplied transports: a reqwest client, a test double, and a custom retry policy.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use bytes::Bytes;
use futures_util::StreamExt;
use serial_test::serial;

use super::*;
use crate::client::config::ClientConfigBuilder;
use crate::http::retry::HttpRetryPolicy;
use crate::http::transport::{HttpTransport, TransportBody, TransportError, TransportFuture, TransportResponse};
use crate::provider::{OutboundPolicy, set_outbound_policy};
use crate::types::{ChatCompletionRequest, Message, UserContent, UserMessage};

const CHAT_REPLY: &str = r#"{"id":"chatcmpl-transport","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello from the mock"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;

const STREAM_REPLY: &str = concat!(
    "data: {\"id\":\"chatcmpl-transport\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Mocked\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-transport\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini\",",
    "\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

/// The parts of a request a test inspects.
#[derive(Clone, Debug)]
struct Recorded {
    uri: String,
    headers: ::http::HeaderMap,
    body: Bytes,
}

/// A transport that answers without a socket and records every request.
#[derive(Default)]
struct MockTransport {
    recorded: Mutex<Vec<Recorded>>,
    statuses: Mutex<VecDeque<u16>>,
}

impl MockTransport {
    fn with_statuses(statuses: impl IntoIterator<Item = u16>) -> Self {
        Self {
            recorded: Mutex::new(Vec::new()),
            statuses: Mutex::new(statuses.into_iter().collect()),
        }
    }

    fn recorded(&self) -> Vec<Recorded> {
        self.recorded.lock().expect("mock transport lock").clone()
    }
}

impl HttpTransport for MockTransport {
    fn execute<'a>(
        &'a self,
        request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        Box::pin(async move {
            self.recorded.lock().expect("mock transport lock").push(Recorded {
                uri: request.uri().to_string(),
                headers: request.headers().clone(),
                body: request.body().clone(),
            });
            let status = self
                .statuses
                .lock()
                .expect("mock status lock")
                .pop_front()
                .unwrap_or(::http::StatusCode::OK.as_u16());
            let streaming = std::str::from_utf8(request.body()).is_ok_and(|body| body.contains("\"stream\":true"));
            let reply = if status == ::http::StatusCode::OK.as_u16() {
                if streaming { STREAM_REPLY } else { CHAT_REPLY }
            } else {
                ""
            };
            let mut response = ::http::Response::new(TransportBody::from_bytes(Bytes::from_static(reply.as_bytes())));
            *response.status_mut() = ::http::StatusCode::from_u16(status).expect("valid mock status");
            Ok(response)
        })
    }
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

fn client_with(transport: Arc<dyn HttpTransport>) -> DefaultClient {
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .http_transport(transport)
        .build();
    DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction")
}

async fn streamed_content(client: &DefaultClient) -> String {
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

#[tokio::test]
#[serial(outbound_policy)]
async fn a_test_double_serves_chat_and_stream_without_network() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::default());
    let client = client_with(transport.clone());

    let reply = client
        .chat(chat_request())
        .await
        .expect("the mock serves the chat call");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));
    assert_eq!(streamed_content(&client).await, "Mocked");

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 2, "one unary call and one stream reach the transport");
    assert!(recorded[0].uri.ends_with("/chat/completions"), "{}", recorded[0].uri);
    assert!(
        std::str::from_utf8(&recorded[1].body).is_ok_and(|body| body.contains("\"stream\":true")),
        "the streamed request must ask the provider to stream"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn deny_private_refuses_a_loopback_base_url_with_a_supplied_client() {
    fn client_with(config: ClientConfigBuilder) -> DefaultClient {
        let config = config.base_url("http://127.0.0.1:9/v1").load_env(false).build();
        DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction")
    }

    set_outbound_policy(OutboundPolicy::DenyPrivate);
    let supplied_client = client_with(ClientConfigBuilder::new("test-key").http_transport(Arc::new(
        crate::http::transport::ReqwestTransport::new(reqwest::Client::new()),
    )));
    let reqwest_error = supplied_client
        .chat(chat_request())
        .await
        .expect_err("loopback must be refused for a supplied reqwest client");
    let transport = Arc::new(MockTransport::default());
    let mock_client = client_with(ClientConfigBuilder::new("test-key").http_transport(transport.clone()));
    let transport_error = mock_client
        .chat(chat_request())
        .await
        .expect_err("loopback must be refused for a supplied transport");
    set_outbound_policy(OutboundPolicy::Off);

    assert!(
        matches!(reqwest_error, LiterLlmError::OutboundForbidden { .. }),
        "a supplied reqwest client must not bypass URL validation: {reqwest_error:?}"
    );
    assert!(
        matches!(transport_error, LiterLlmError::OutboundForbidden { .. }),
        "a supplied transport must not bypass URL validation: {transport_error:?}"
    );
    assert!(
        transport.recorded().is_empty(),
        "the refused request must never reach the transport"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_custom_retry_policy_shortens_the_delay_between_attempts() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::with_statuses([503, 503, 200]));
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .http_transport(transport.clone())
        .http_retry_policy(
            HttpRetryPolicy::new()
                .with_base_delay(Duration::from_millis(1))
                .with_max_delay(Duration::from_millis(2))
                .with_jitter(false),
        )
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    let started = Instant::now();
    let reply = client
        .chat(chat_request())
        .await
        .expect("the call succeeds after two retries");
    let elapsed = started.elapsed();

    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));
    assert_eq!(transport.recorded().len(), 3, "two retries then a success");
    assert!(
        elapsed < Duration::from_millis(500),
        "the default 1 s base delay would dominate this call: {elapsed:?}"
    );
}

/// A local server that answers two requests, chat then stream, and reports the value of one header.
fn serve_two_requests() -> (String, std::thread::JoinHandle<Vec<Option<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the local server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("local address"));
    let handle = std::thread::spawn(move || {
        (0..2)
            .map(|index| {
                let (stream, _) = listener.accept().expect("accept a request");
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).expect("read the request line");
                let mut header = None;
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("read a header line");
                    if line.trim_end().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("x-transport-test") {
                            header = Some(value.trim().to_owned());
                        }
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().expect("a numeric content length");
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("read the request body");
                let (content_type, reply) = if index == 0 {
                    ("application/json", CHAT_REPLY)
                } else {
                    ("text/event-stream", STREAM_REPLY)
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .expect("write the reply");
                header
            })
            .collect()
    });
    (base_url, handle)
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_supplied_reqwest_client_carries_unary_and_streaming_calls() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve_two_requests();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-transport-test",
        reqwest::header::HeaderValue::from_static("caller-supplied"),
    );
    let supplied = reqwest::Client::builder()
        .no_proxy()
        .default_headers(headers)
        .build()
        .expect("the supplied client builds");
    let config = ClientConfigBuilder::new("test-key")
        .base_url(base_url)
        .load_env(false)
        .http_transport(Arc::new(crate::http::transport::ReqwestTransport::new(supplied)))
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    let reply = client
        .chat(chat_request())
        .await
        .expect("the supplied client serves the chat call");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));
    assert_eq!(streamed_content(&client).await, "Mocked");

    let seen = server.join().expect("join the local server");
    assert_eq!(
        seen,
        vec![Some("caller-supplied".to_owned()); 2],
        "the supplied client's default header must reach both the unary and the streaming call"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_configured_header_reaches_a_supplied_transport_on_both_calls() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::default());
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .header("x-transport-test", "configured")
        .expect("valid header")
        .http_transport(transport.clone())
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    client.chat(chat_request()).await.expect("chat call");
    streamed_content(&client).await;

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 2, "one unary call and one stream reach the transport");
    for request in &recorded {
        assert_eq!(
            request
                .headers
                .get("x-transport-test")
                .and_then(|value| value.to_str().ok()),
            Some("configured"),
            "a configured default header must reach a supplied transport: {}",
            request.uri
        );
    }
}

#[test]
fn blocked_networks_with_a_supplied_transport_is_refused() {
    let unary = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .blocked_networks(vec!["10.0.0.0/8".to_owned()])
        .http_transport(Arc::new(MockTransport::default()))
        .build();
    let stream = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .blocked_networks(vec!["10.0.0.0/8".to_owned()])
        .http_stream_transport(Arc::new(MockTransport::default()))
        .build();

    for config in [unary, stream] {
        let error = match DefaultClient::new(config, Some("gpt-4o-mini")) {
            Ok(_) => panic!("a supplied transport cannot enforce blocked_networks"),
            Err(error) => error,
        };
        assert!(
            matches!(error, LiterLlmError::BadRequest { .. }),
            "the unenforceable rule must be refused, not dropped: {error:?}"
        );
    }
}

/// A transport that fails every attempt with one fixed error and counts the attempts.
struct FailingTransport {
    error: TransportError,
    attempts: std::sync::atomic::AtomicU32,
}

impl FailingTransport {
    fn new(error: TransportError) -> Self {
        Self {
            error,
            attempts: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn attempts(&self) -> u32 {
        self.attempts.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl HttpTransport for FailingTransport {
    fn execute<'a>(
        &'a self,
        _request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        self.attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let error = self.error.clone();
        Box::pin(async move { Err(error) })
    }
}

fn failing_client(transport: Arc<FailingTransport>) -> DefaultClient {
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .max_retries(2)
        .http_retry_policy(
            HttpRetryPolicy::new()
                .with_base_delay(Duration::from_millis(1))
                .with_max_delay(Duration::from_millis(2))
                .with_jitter(false),
        )
        .http_transport(transport)
        .build();
    DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction")
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_connect_timeout_is_retried_and_stays_a_timeout() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(FailingTransport::new(TransportError::connect_timeout(
        "connect timed out",
    )));
    let client = failing_client(transport.clone());

    let error = client.chat(chat_request()).await.expect_err("every attempt fails");

    assert_eq!(transport.attempts(), 3, "a connect timeout uses the retry budget");
    assert!(
        matches!(error, LiterLlmError::Timeout),
        "a connect timeout stays a Timeout once retries are exhausted: {error:?}"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_timeout_after_the_connection_opened_is_not_retried() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(FailingTransport::new(TransportError::timeout("read timed out")));
    let client = failing_client(transport.clone());

    let error = client.chat(chat_request()).await.expect_err("the attempt times out");

    assert_eq!(
        transport.attempts(),
        1,
        "a request that may be running is never sent twice"
    );
    assert!(matches!(error, LiterLlmError::Timeout), "{error:?}");
}

#[tokio::test]
#[serial(outbound_policy)]
async fn url_credentials_reach_a_supplied_transport_as_basic_auth() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::default());
    let config = ClientConfigBuilder::new("")
        .base_url("http://alice:secret@transport.invalid/v1")
        .load_env(false)
        .http_transport(transport.clone())
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    client
        .chat(chat_request())
        .await
        .expect("a credentialed base URL must still authenticate");

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1);
    assert!(
        !recorded[0].uri.contains("alice"),
        "the credentials must not reach the transport inside the URL: {}",
        recorded[0].uri
    );
    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("alice:secret")
    );
    assert_eq!(
        recorded[0]
            .headers
            .get(::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some(expected.as_str()),
        "a supplied transport must receive the Basic header the reqwest client used to get"
    );
}

/// A transport that answers with a chat reply after `delay`, counting calls.
struct DelayedTransport {
    delay: Duration,
    calls: std::sync::atomic::AtomicU32,
}

impl DelayedTransport {
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            calls: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn calls(&self) -> u32 {
        self.calls.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl HttpTransport for DelayedTransport {
    fn execute<'a>(
        &'a self,
        _request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            let mut response =
                ::http::Response::new(TransportBody::from_bytes(Bytes::from_static(CHAT_REPLY.as_bytes())));
            *response.status_mut() = ::http::StatusCode::OK;
            Ok(response)
        })
    }
}

fn delayed_client(client_timeout: Duration, delay: Duration) -> (DefaultClient, Arc<DelayedTransport>) {
    let transport = Arc::new(DelayedTransport::new(delay));
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .timeout(client_timeout)
        .max_retries(0)
        .http_transport(transport.clone())
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");
    (client, transport)
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_per_request_timeout_ends_a_slow_call_early_without_changing_the_client_default() {
    set_outbound_policy(OutboundPolicy::Off);
    let (client, transport) = delayed_client(Duration::from_secs(5), Duration::from_millis(150));

    let error = client
        .chat_with(
            chat_request(),
            CallOptions::new().with_timeout(Duration::from_millis(20)),
        )
        .await
        .expect_err("the per-request timeout must end the slow attempt");

    assert!(
        matches!(error, LiterLlmError::Timeout),
        "a per-request timeout must surface as Timeout: {error:?}"
    );
    assert_eq!(
        transport.calls(),
        1,
        "the attempt reached the transport before it timed out"
    );

    let reply = client
        .chat(chat_request())
        .await
        .expect("the client default timeout must be unchanged by the previous call");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));
    assert_eq!(transport.calls(), 2, "the default-timeout call reached the transport");
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_per_request_timeout_longer_than_the_client_default_extends_the_call() {
    set_outbound_policy(OutboundPolicy::Off);
    let (client, _transport) = delayed_client(Duration::from_millis(30), Duration::from_millis(150));

    let reply = client
        .chat_with(chat_request(), CallOptions::new().with_timeout(Duration::from_secs(2)))
        .await
        .expect("a per-request timeout must extend past the client default");

    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));

    let error = client
        .chat(chat_request())
        .await
        .expect_err("the client default must still end a slower call");
    assert!(matches!(error, LiterLlmError::Timeout), "{error:?}");
}

#[tokio::test]
#[serial(outbound_policy)]
async fn per_request_headers_override_defaults_for_one_call_and_never_try_auth() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::default());
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .header("x-scope", "client")
        .expect("valid header")
        .header("x-shared", "client")
        .expect("valid header")
        .http_transport(transport.clone())
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    client
        .chat_with(
            chat_request(),
            CallOptions::new()
                .with_header("x-scope", "call")
                .with_header("x-shared", "call"),
        )
        .await
        .expect("the call succeeds");

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1);
    let header = |name: &str| {
        recorded[0]
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    assert_eq!(header("x-scope").as_deref(), Some("call"), "a per-call header wins");
    assert_eq!(
        header("x-shared").as_deref(),
        Some("call"),
        "a per-call header wins without leaving the default as a second value"
    );
    assert!(
        header("authorization").is_some_and(|value| value.starts_with("Bearer ")),
        "the provider credential must still be sent"
    );

    let error = client
        .chat_with(
            chat_request(),
            CallOptions::new().with_header("Authorization", "Bearer forged"),
        )
        .await
        .expect_err("a per-call header cannot replace the provider credential");
    assert!(
        matches!(error, LiterLlmError::InvalidHeader { .. }),
        "an authentication header must be refused: {error:?}"
    );
    assert_eq!(
        transport.recorded().len(),
        1,
        "a refused header must never reach the transport"
    );

    client.chat(chat_request()).await.expect("a later call succeeds");
    let recorded = transport.recorded();
    let later = recorded.last().expect("the later call reached the transport");
    assert_eq!(
        later.headers.get("x-scope").and_then(|value| value.to_str().ok()),
        Some("client"),
        "per-call headers must not persist on later calls"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn an_idempotency_key_option_reaches_the_header() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::default());
    let client = client_with(transport.clone());

    client
        .chat_with(chat_request(), CallOptions::new().with_idempotency_key("req-abc-123"))
        .await
        .expect("the call succeeds");

    let recorded = transport.recorded();
    assert_eq!(
        recorded[0]
            .headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok()),
        Some("req-abc-123"),
        "the Idempotency-Key header must reach the wire"
    );

    client.chat(chat_request()).await.expect("a later call succeeds");
    assert!(
        transport.recorded()[1].headers.get("idempotency-key").is_none(),
        "the key must not persist on a later call"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_per_request_retry_budget_overrides_the_client_default() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::with_statuses([503, 200]));
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .max_retries(0)
        .http_retry_policy(
            HttpRetryPolicy::new()
                .with_base_delay(Duration::from_millis(1))
                .with_max_delay(Duration::from_millis(2))
                .with_jitter(false),
        )
        .http_transport(transport.clone())
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    client
        .chat_with(chat_request(), CallOptions::new().with_max_retries(1))
        .await
        .expect("the per-call retry budget allows one retry");
    assert_eq!(transport.recorded().len(), 2);
}

#[cfg(feature = "tower")]
#[tokio::test]
#[serial(outbound_policy)]
async fn per_request_options_survive_the_tower_stack() {
    use crate::tower::ServiceExt;
    use crate::tower::service::LlmService;
    use crate::tower::types::{LlmRequest, LlmResponse};

    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::default());
    let client = client_with(transport.clone());
    let service = LlmService::new(client);

    let request = LlmRequest::Chat(chat_request()).with_options(
        CallOptions::new()
            .with_header("x-call", "through-the-stack")
            .with_idempotency_key("idem-stack"),
    );
    let response = service.oneshot(request).await.expect("the stack call succeeds");
    assert!(matches!(response, LlmResponse::Chat(_)));

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].headers.get("x-call").and_then(|value| value.to_str().ok()),
        Some("through-the-stack"),
        "a per-call header must pass through every layer"
    );
    assert_eq!(
        recorded[0]
            .headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok()),
        Some("idem-stack"),
        "the idempotency key must reach the HTTP layer through the stack"
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn per_request_options_reach_a_streaming_call() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(MockTransport::default());
    let client = client_with(transport.clone());

    let mut stream = client
        .chat_stream_with(
            chat_request(),
            CallOptions::new()
                .with_header("x-stream-call", "1")
                .with_idempotency_key("stream-key"),
        )
        .await
        .expect("the stream starts");
    while let Some(chunk) = stream.next().await {
        chunk.expect("stream chunk");
    }

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0]
            .headers
            .get("x-stream-call")
            .and_then(|value| value.to_str().ok()),
        Some("1"),
        "a per-call header must reach a streaming request"
    );
    assert_eq!(
        recorded[0]
            .headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok()),
        Some("stream-key"),
        "a per-call idempotency key must reach a streaming request"
    );
}

/// A local HTTP server that answers each request after `delay` with a chat reply.
fn serve_slow_chat(delay: Duration) -> (String, tokio::task::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the slow server");
    listener.set_nonblocking(true).expect("nonblocking listener");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("slow server address"));
    let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};

                let mut request = [0_u8; 4096];
                let _ = socket.read(&mut request).await;
                tokio::time::sleep(delay).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{CHAT_REPLY}",
                    CHAT_REPLY.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (base_url, handle)
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_per_request_timeout_overrides_the_built_clients_own_timeout() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve_slow_chat(Duration::from_millis(250));
    let config = ClientConfigBuilder::new("test-key")
        .base_url(base_url)
        .load_env(false)
        .timeout(Duration::from_millis(100))
        .max_retries(0)
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    let reply = client
        .chat_with(chat_request(), CallOptions::new().with_timeout(Duration::from_secs(2)))
        .await
        .expect("a per-request timeout must extend past the client the crate builds");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello from the mock"));

    let error = client
        .chat(chat_request())
        .await
        .expect_err("the client default must still end the slower call");
    assert!(matches!(error, LiterLlmError::Timeout), "{error:?}");
    server.abort();
}

/// A transport that delays the response headers and then the single body chunk separately.
struct SplitDelayTransport {
    header_delay: Duration,
    body_delay: Duration,
}

impl HttpTransport for SplitDelayTransport {
    fn execute<'a>(
        &'a self,
        _request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        Box::pin(async move {
            tokio::time::sleep(self.header_delay).await;
            let body_delay = self.body_delay;
            let body = futures_util::stream::once(async move {
                tokio::time::sleep(body_delay).await;
                Ok(Bytes::from_static(CHAT_REPLY.as_bytes()))
            });
            let mut response = ::http::Response::new(TransportBody::from_stream(body));
            *response.status_mut() = ::http::StatusCode::OK;
            Ok(response)
        })
    }
}

#[tokio::test]
#[serial(outbound_policy)]
async fn one_attempt_timeout_covers_the_send_and_the_body_read_together() {
    set_outbound_policy(OutboundPolicy::Off);
    let transport = Arc::new(SplitDelayTransport {
        header_delay: Duration::from_millis(60),
        body_delay: Duration::from_millis(60),
    });
    let config = ClientConfigBuilder::new("test-key")
        .base_url("http://transport.invalid/v1")
        .load_env(false)
        .timeout(Duration::from_millis(100))
        .max_retries(0)
        .http_transport(transport)
        .build();
    let client = DefaultClient::new(config, Some("gpt-4o-mini")).expect("client construction");

    let error = client
        .chat(chat_request())
        .await
        .expect_err("the body read must share the attempt deadline with the send");
    assert!(
        matches!(error, LiterLlmError::Timeout),
        "60 ms to the headers plus 60 ms for the body must exceed the 100 ms attempt: {error:?}"
    );
}
