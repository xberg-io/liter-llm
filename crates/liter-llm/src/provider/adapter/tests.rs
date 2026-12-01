use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;

use futures_util::StreamExt;
use serde_json::json;
use serial_test::serial;

use super::*;
use crate::client::{ClientConfigBuilder, DefaultClient, LlmClient};
use crate::provider::{OutboundPolicy, set_outbound_policy};
use crate::types::{ChatCompletionRequest, FinishReason};

/// One request the local server took.
struct Recorded {
    line: String,
    headers: Vec<(String, String)>,
    body: serde_json::Value,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A local server that answers `count` requests with `reply`.
///
/// `base_url` ends in `/v1`, the path the tests' adapters build on.
fn serve(reply: Vec<u8>, content_type: &'static str, count: usize) -> (String, JoinHandle<Vec<Recorded>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the local server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("local address"));
    let handle = std::thread::spawn(move || {
        (0..count)
            .map(|_| {
                let (stream, _) = listener.accept().expect("accept a request");
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).expect("read the request line");
                let mut headers = Vec::new();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).expect("read a header line");
                    if header.trim_end().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        let value = value.trim().to_owned();
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.parse().expect("a numeric content length");
                        }
                        headers.push((name.to_owned(), value));
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("read the request body");
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                )
                .into_bytes();
                response.extend_from_slice(&reply);
                reader.get_mut().write_all(&response).expect("write the reply");
                Recorded {
                    line: line.trim_end().to_owned(),
                    headers,
                    body: serde_json::from_slice(&body).expect("a JSON request body"),
                }
            })
            .collect()
    });
    (base_url, handle)
}

/// One chunk of a test stream.
fn chunk(content: &str, finish: Option<FinishReason>) -> ChatCompletionChunk {
    serde_json::from_value(json!({
        "id": "acme-1",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fast-1",
        "choices": [{
            "index": 0,
            "delta": {"content": content},
            "finish_reason": finish,
        }],
    }))
    .expect("a test chunk")
}

fn chat_request(model: &str) -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: model.into(),
        messages: vec![],
        ..Default::default()
    }
}

/// A gateway that takes the canonical chat body, adds its own flag and answers `{"reply": ...}`.
struct Gateway {
    base_url: String,
}

impl ProviderAdapter for Gateway {
    fn name(&self) -> &str {
        "acme"
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
        format!("{}{endpoint_path}", self.base_url)
    }

    fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
        body["acme"] = json!(true);
        Ok(())
    }

    fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
        let reply = body["reply"].take();
        *body = json!({
            "id": "acme-1",
            "object": "chat.completion",
            "created": 0,
            "model": "fast-1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": reply},
                "finish_reason": "stop",
            }],
        });
        Ok(())
    }
}

/// The same [`Gateway`] at `base_url`, as the client holds it.
fn gateway(base_url: String) -> Arc<dyn ProviderAdapter> {
    Arc::new(Gateway { base_url })
}

/// An adapter whose streams read `{"text": ..., "finish": ...}` events, as neither the
/// default SSE parser nor the Bedrock event-stream parser would.
struct TextEvents {
    base_url: String,
    format: StreamFormat,
    stream_path: &'static str,
}

impl ProviderAdapter for TextEvents {
    fn name(&self) -> &str {
        "acme"
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
        format!("{}{endpoint_path}", self.base_url)
    }

    fn build_stream_url(&self, _endpoint_path: &str, _model: &str) -> String {
        format!("{}{}", self.base_url, self.stream_path)
    }

    fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        let event: serde_json::Value = serde_json::from_str(event_data).map_err(|error| LiterLlmError::Streaming {
            message: format!("acme sent an unreadable event: {error}"),
        })?;
        let text = event["text"].as_str().unwrap_or_default();
        let finish = match event["finish"].as_str() {
            Some("stop") => Some(FinishReason::Stop),
            _ => None,
        };
        Ok(Some(chunk(text, finish)))
    }

    fn stream_format(&self) -> StreamFormat {
        self.format
    }
}

fn text_events(base_url: String, format: StreamFormat, stream_path: &'static str) -> Arc<dyn ProviderAdapter> {
    Arc::new(TextEvents {
        base_url,
        format,
        stream_path,
    })
}

fn client(config: ClientConfigBuilder, adapter: Arc<dyn ProviderAdapter>) -> DefaultClient {
    DefaultClient::with_provider(config.build(), adapter).expect("client construction should succeed")
}

/// Revert line: resolve the provider from the model instead of from the adapter, and this
/// request goes to OpenAI (or fails on the missing key) rather than to the local server.
#[tokio::test]
#[serial(outbound_policy)]
async fn chat_goes_to_the_adapter_and_passes_through_its_transforms() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve(br#"{"reply":"hello from acme"}"#.to_vec(), "application/json", 1);

    let reply = client(ClientConfigBuilder::new("acme-key"), gateway(base_url))
        .chat(chat_request("acme/fast-1"))
        .await
        .expect("the chat call should succeed");
    let requests = server.join().expect("join the local server");

    assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(requests[0].header("authorization"), Some("Bearer acme-key"));
    assert_eq!(
        requests[0].body["model"],
        json!("fast-1"),
        "the adapter's prefix is stripped"
    );
    assert_eq!(requests[0].body["acme"], json!(true), "transform_request ran");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("hello from acme"));
}

/// A gateway that declares it reads the typed cache markers and keeps the body it saw.
struct CacheAwareGateway {
    base_url: String,
    seen: std::sync::Mutex<Option<serde_json::Value>>,
}

impl ProviderAdapter for CacheAwareGateway {
    fn name(&self) -> &str {
        "acme"
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
        format!("{}{endpoint_path}", self.base_url)
    }

    fn accepts_cache_control(&self) -> bool {
        true
    }

    fn accepts_tool_result_error(&self) -> bool {
        true
    }

    fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
        *self.seen.lock().expect("the seen body lock") = Some(body.clone());
        Ok(())
    }

    fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
        let reply = body["reply"].take();
        *body = json!({
            "id": "acme-1",
            "object": "chat.completion",
            "created": 0,
            "model": "fast-1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": reply},
                "finish_reason": "stop",
            }],
        });
        Ok(())
    }
}

/// A system message with a cache breakpoint and an error tool result.
fn cached_turn_request(model: &str) -> ChatCompletionRequest {
    use crate::types::{CacheControl, Message, SystemMessage, ToolMessage, UserContent};

    ChatCompletionRequest {
        model: model.into(),
        messages: vec![
            Message::System(SystemMessage {
                content: "sys".into(),
                name: None,
                cache_control: Some(CacheControl::ephemeral()),
            }),
            Message::Tool(ToolMessage {
                content: UserContent::Text("out".into()),
                tool_call_id: "call_1".into(),
                name: None,
                is_error: Some(true),
            }),
        ],
        ..Default::default()
    }
}

/// Revert line: drop the `accepts_cache_control`/`accepts_tool_result_error` forwarding on
/// `AdapterProvider`, and the transform below receives neither marker.
#[tokio::test]
#[serial(outbound_policy)]
async fn typed_cache_markers_reach_an_adapter_that_declares_them() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve(br#"{"reply":"ok"}"#.to_vec(), "application/json", 1);
    let adapter = Arc::new(CacheAwareGateway {
        base_url,
        seen: std::sync::Mutex::new(None),
    });

    client(
        ClientConfigBuilder::new("acme-key"),
        adapter.clone() as Arc<dyn ProviderAdapter>,
    )
    .chat(cached_turn_request("acme/fast-1"))
    .await
    .expect("the chat call should succeed");
    let _ = server.join().expect("join the local server");

    let seen = adapter
        .seen
        .lock()
        .expect("the seen body lock")
        .clone()
        .expect("transform_request ran");
    assert_eq!(seen["messages"][0]["cache_control"]["type"], json!("ephemeral"));
    assert_eq!(seen["messages"][1]["is_error"], json!(true));
}

/// The defaults stay `false`: an adapter that declares nothing sees the stripped body, as
/// before these methods existed.
#[tokio::test]
#[serial(outbound_policy)]
async fn typed_cache_markers_stay_stripped_for_an_adapter_that_declares_nothing() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve(br#"{"reply":"ok"}"#.to_vec(), "application/json", 1);

    client(ClientConfigBuilder::new("acme-key"), gateway(base_url))
        .chat(cached_turn_request("acme/fast-1"))
        .await
        .expect("the chat call should succeed");
    let requests = server.join().expect("join the local server");

    assert!(requests[0].body["messages"][0].get("cache_control").is_none());
    assert!(requests[0].body["messages"][1].get("is_error").is_none());
}

/// Revert line: parse the events with the default OpenAI chunk parser instead of the
/// adapter's, and this stream fails on the first event.
#[tokio::test]
#[serial(outbound_policy)]
async fn sse_stream_events_go_through_the_adapter_parser() {
    set_outbound_policy(OutboundPolicy::Off);
    let reply = b"data: {\"text\":\"Hel\"}\n\ndata: {\"text\":\"lo\",\"finish\":\"stop\"}\n\n".to_vec();
    let (base_url, server) = serve(reply, "text/event-stream", 1);

    let chunks: Vec<ChatCompletionChunk> = client(
        ClientConfigBuilder::new("acme-key"),
        text_events(base_url, StreamFormat::Sse, "/stream"),
    )
    .chat_stream(chat_request("fast-1"))
    .await
    .expect("the stream should open")
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .collect::<Result<Vec<_>>>()
    .expect("every event should parse");
    let requests = server.join().expect("join the local server");

    assert_eq!(requests[0].line, "POST /v1/stream HTTP/1.1");
    assert_eq!(requests[0].body["stream"], json!(true));
    let text: String = chunks
        .iter()
        .flat_map(|chunk| chunk.choices.iter())
        .filter_map(|choice| choice.delta.content.clone())
        .collect();
    assert_eq!(text, "Hello");
    assert_eq!(
        chunks.last().expect("a chunk").choices[0].finish_reason,
        Some(FinishReason::Stop)
    );
}

/// Build one AWS EventStream frame: prelude, headers, payload, message CRC.
fn frame(event_type: &str, payload: &str) -> Vec<u8> {
    frame_with(&[(":message-type", "event"), (":event-type", event_type)], payload)
}

/// Build one AWS EventStream frame from its own headers.
fn frame_with(headers: &[(&str, &str)], payload: &str) -> Vec<u8> {
    // Frame prelude: total length, headers length, prelude CRC.
    const PRELUDE: usize = 12;
    // Message CRC that closes the frame.
    const MESSAGE_CRC: usize = 4;
    // Header value type byte for a string value.
    const HEADER_TYPE_STRING: u8 = 7;
    let headers = {
        let mut encoded = Vec::new();
        for (name, value) in headers {
            encoded.push(u8::try_from(name.len()).expect("a short header name"));
            encoded.extend_from_slice(name.as_bytes());
            encoded.push(HEADER_TYPE_STRING);
            encoded.extend_from_slice(&u16::try_from(value.len()).expect("a short header value").to_be_bytes());
            encoded.extend_from_slice(value.as_bytes());
        }
        encoded
    };
    let total = PRELUDE + headers.len() + payload.len() + MESSAGE_CRC;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&u32::try_from(total).expect("a short frame").to_be_bytes());
    frame.extend_from_slice(&u32::try_from(headers.len()).expect("short headers").to_be_bytes());
    frame.extend_from_slice(&crc32(&frame).to_be_bytes());
    frame.extend_from_slice(&headers);
    frame.extend_from_slice(payload.as_bytes());
    frame.extend_from_slice(&crc32(&frame).to_be_bytes());
    frame
}

/// CRC-32/ISO-HDLC, the checksum of an EventStream frame.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// The adapter's own `base_url` is a name; a client `base_url` moves it to that host, which
/// is how a test points an adapter at a mock server.
#[tokio::test]
#[serial(outbound_policy)]
async fn a_client_base_url_moves_the_adapter_to_another_host() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve(br#"{"reply":"rebased"}"#.to_vec(), "application/json", 1);

    let reply = client(
        ClientConfigBuilder::new("acme-key").base_url(base_url),
        gateway("https://api.acme.example/v1".into()),
    )
    .chat(chat_request("fast-1"))
    .await
    .expect("the chat call should succeed");
    let requests = server.join().expect("join the local server");

    assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("rebased"));
}

/// Revert line: drop the adapter early return in `resolve_provider_for_model`, and
/// `ollama/llama3` goes to the native Ollama provider instead of the adapter.
#[tokio::test]
#[serial(outbound_policy)]
async fn a_model_naming_another_provider_still_goes_to_the_adapter() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve(br#"{"reply":"pinned"}"#.to_vec(), "application/json", 2);
    let client = client(
        ClientConfigBuilder::new("acme-key").base_url(base_url),
        gateway("https://api.acme.example/v1".into()),
    );

    for model in ["openai/gpt-4o", "ollama/llama3"] {
        client
            .chat(chat_request(model))
            .await
            .expect("the chat call should succeed");
    }
    let requests = server.join().expect("join the local server");

    assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(
        requests[0].body["model"],
        json!("openai/gpt-4o"),
        "only the adapter's own prefix is stripped"
    );
    assert_eq!(requests[1].line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(requests[1].body["model"], json!("ollama/llama3"));
}

/// A managed client routes its requests through the adapter from its config, so Tower
/// middleware wraps the adapter rather than a detected provider.
#[cfg(feature = "tower")]
#[tokio::test]
#[serial(outbound_policy)]
async fn a_managed_client_uses_the_adapter_from_its_config() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve(br#"{"reply":"managed hello"}"#.to_vec(), "application/json", 1);
    let config = ClientConfigBuilder::new("acme-key")
        .provider_adapter(gateway(base_url))
        .build();

    let reply = crate::client::managed::ManagedClient::new(config, None)
        .expect("the managed client should build")
        .chat(chat_request("fast-1"))
        .await
        .expect("the chat call should succeed");
    let requests = server.join().expect("join the local server");

    assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(requests[0].body["acme"], json!(true), "transform_request ran");
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("managed hello"));
}

/// Revert line: parse the stream with the Bedrock reader in the event-stream arm, and this
/// stream fails on a payload Bedrock does not read.
#[tokio::test]
#[serial(outbound_policy)]
async fn eventstream_events_go_through_the_adapter_parser() {
    set_outbound_policy(OutboundPolicy::Off);
    let mut reply = frame("acme", r#"{"text":"Hi"}"#);
    reply.extend(frame("acme", r#"{"text":"!","finish":"stop"}"#));
    let (base_url, server) = serve(reply, "application/vnd.amazon.eventstream", 1);

    let chunks: Vec<ChatCompletionChunk> = client(
        ClientConfigBuilder::new("acme-key"),
        text_events(base_url, StreamFormat::AwsEventStream, "/events"),
    )
    .chat_stream(chat_request("fast-1"))
    .await
    .expect("the stream should open")
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .collect::<Result<Vec<_>>>()
    .expect("every event should parse");
    let requests = server.join().expect("join the local server");

    assert_eq!(requests[0].line, "POST /v1/events HTTP/1.1");
    let text: String = chunks
        .iter()
        .flat_map(|chunk| chunk.choices.iter())
        .filter_map(|choice| choice.delta.content.clone())
        .collect();
    assert_eq!(text, "Hi!");
}

/// An adapter whose parser rejects every event and whose error mapping marks the rejection,
/// so a mapped error is distinguishable from a raw one.
struct RejectingEvents {
    base_url: String,
    format: StreamFormat,
}

impl ProviderAdapter for RejectingEvents {
    fn name(&self) -> &str {
        "acme"
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
        format!("{}{endpoint_path}", self.base_url)
    }

    fn parse_stream_event(&self, _event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        Err(LiterLlmError::Streaming {
            message: "acme rejected the event".into(),
        })
    }

    fn map_error(&self, error: LiterLlmError) -> LiterLlmError {
        match error {
            LiterLlmError::Streaming { message } => LiterLlmError::BadRequest {
                message: format!("acme: {message}"),
                status: 400,
                upstream: None,
            },
            other => other,
        }
    }

    fn stream_format(&self) -> StreamFormat {
        self.format
    }
}

/// Revert line: map only the error of a stream that fails to open, and the event parser's
/// error reaches the caller unmapped.
#[tokio::test]
#[serial(outbound_policy)]
async fn a_parser_error_mid_stream_goes_through_the_adapter_error_mapping() {
    set_outbound_policy(OutboundPolicy::Off);
    let (base_url, server) = serve(b"data: {\"text\":\"Hel\"}\n\n".to_vec(), "text/event-stream", 1);
    let adapter: Arc<dyn ProviderAdapter> = Arc::new(RejectingEvents {
        base_url,
        format: StreamFormat::Sse,
    });

    let items: Vec<Result<ChatCompletionChunk>> = client(ClientConfigBuilder::new("acme-key"), adapter)
        .chat_stream(chat_request("fast-1"))
        .await
        .expect("the stream should open")
        .collect()
        .await;
    server.join().expect("join the local server");

    match items.first() {
        Some(Err(LiterLlmError::BadRequest { message, status, .. })) => {
            assert_eq!(*status, 400);
            assert!(message.starts_with("acme: "), "mapped message, got {message}");
        }
        other => panic!("expected the adapter's mapped error, got {other:?}"),
    }
}

/// Revert line: map the event parser's errors only, and the exception frame stays the
/// EventStream decoder's own error, which never reaches the adapter's mapping.
#[tokio::test]
#[serial(outbound_policy)]
async fn an_eventstream_exception_frame_goes_through_the_adapter_error_mapping() {
    set_outbound_policy(OutboundPolicy::Off);
    let frame = frame_with(
        &[(":message-type", "exception"), (":exception-type", "unknownException")],
        r#"{"message":"acme said no"}"#,
    );
    let (base_url, server) = serve(frame, "application/vnd.amazon.eventstream", 1);
    let adapter: Arc<dyn ProviderAdapter> = Arc::new(RejectingEvents {
        base_url,
        format: StreamFormat::AwsEventStream,
    });

    let items: Vec<Result<ChatCompletionChunk>> = client(ClientConfigBuilder::new("acme-key"), adapter)
        .chat_stream(chat_request("fast-1"))
        .await
        .expect("the stream should open")
        .collect()
        .await;
    server.join().expect("join the local server");

    match items.first() {
        Some(Err(LiterLlmError::BadRequest { message, .. })) => {
            assert!(message.starts_with("acme: "), "mapped message, got {message}");
            assert!(
                message.contains("acme said no"),
                "the frame's message survives: {message}"
            );
        }
        other => panic!("expected the adapter's mapped error, got {other:?}"),
    }
}

/// An adapter that streams a chunk of its own shaping, tool-call indices included.
struct PlainChunks {
    base_url: String,
}

impl ProviderAdapter for PlainChunks {
    fn name(&self) -> &str {
        "acme"
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
        format!("{}{endpoint_path}", self.base_url)
    }

    fn stream_format(&self) -> StreamFormat {
        StreamFormat::AwsEventStream
    }

    fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        // ~keep Parse the adapter's own event, not the default OpenAI chunk parser, so the
        // ~keep indices below reach the transport exactly as the adapter wrote them.
        serde_json::from_str(event_data)
            .map(Some)
            .map_err(|error| LiterLlmError::Streaming {
                message: format!("acme sent an unreadable event: {error}"),
            })
    }
}

/// Revert line: renumber every event-stream provider's tool calls, and choice 1's call moves
/// to index 1, which choice 0's argument delta then also takes.
#[tokio::test]
#[serial(outbound_policy)]
async fn adapter_tool_call_indices_reach_the_caller_unchanged() {
    set_outbound_policy(OutboundPolicy::Off);
    let start = json!({
        "id": "acme-1",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fast-1",
        "choices": [
            {
                "index": 0,
                "delta": {"tool_calls": [
                    {"index": 0, "id": "call_a", "type": "function",
                     "function": {"name": "first", "arguments": ""}},
                ]},
                "finish_reason": null,
            },
            {
                "index": 1,
                "delta": {"tool_calls": [
                    {"index": 0, "id": "call_b", "type": "function",
                     "function": {"name": "second", "arguments": ""}},
                ]},
                "finish_reason": null,
            },
        ],
    });
    let delta = json!({
        "id": "acme-1",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "fast-1",
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "{\"city\":\"Paris\"}"}},
            ]},
            "finish_reason": "tool_calls",
        }],
    });
    let mut reply = frame("acme", &start.to_string());
    reply.extend(frame("acme", &delta.to_string()));
    let (base_url, server) = serve(reply, "application/vnd.amazon.eventstream", 1);
    let adapter: Arc<dyn ProviderAdapter> = Arc::new(PlainChunks { base_url });

    let chunks: Vec<ChatCompletionChunk> = client(ClientConfigBuilder::new("acme-key"), adapter)
        .chat_stream(chat_request("fast-1"))
        .await
        .expect("the stream should open")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()
        .expect("every event should parse");
    server.join().expect("join the local server");

    let indices = |chunk: &ChatCompletionChunk| -> Vec<u32> {
        chunk
            .choices
            .iter()
            .flat_map(|choice| choice.delta.tool_calls.iter().flatten())
            .map(|call| call.index)
            .collect()
    };
    assert_eq!(indices(&chunks[0]), vec![0, 0], "each choice starts its own call at 0");
    assert_eq!(
        indices(&chunks[1]),
        vec![0],
        "choice 0's argument delta keeps its index"
    );
}

/// An adapter's transform owns the tool schemas it sends: the client never adapts them, even
/// when the adapter sits behind a `base_url`.
#[test]
fn an_adapter_owns_its_tool_schemas() {
    let adapter = AdapterProvider::new(gateway("http://gateway.test/v1".into()));
    assert!(
        adapter.tool_schema_policy("any-model").is_none(),
        "a caller-supplied adapter must keep its tool schemas as written"
    );

    let rebased = crate::provider::on_base_url(Box::new(adapter), "http://other.test/v1");
    assert!(
        rebased.tool_schema_policy("any-model").is_none(),
        "a base_url wrapper keeps the adapter's dialect"
    );
}
