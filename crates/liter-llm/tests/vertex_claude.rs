//! Claude models on Vertex AI use the Anthropic publisher route: the URL, the body
//! markers and the Anthropic transforms, while Gemini models keep their own route.
//!
//! A `base_url` names the mock host and the project scope; the publisher path, the
//! request body and the reply parsing are the Vertex provider's.

#![cfg(feature = "native-http")]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

use futures_util::StreamExt;
use liter_llm::client::{ClientConfigBuilder, DefaultClient, LlmClient};
use liter_llm::types::{ChatCompletionRequest, ChatStreamAccumulator, Message, UserMessage};
use serde_json::{Value, json};

/// The project scope the mock server stands in for.
const PROJECT_PATH: &str = "/v1/projects/test-project/locations/us-central1";

const CLAUDE_MODEL: &str = "vertex_ai/claude-sonnet-4-5";
const GEMINI_MODEL: &str = "vertex_ai/gemini-2.0-flash";

struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Captured {
    fn path(&self) -> &str {
        self.request_line.split_whitespace().nth(1).expect("request target")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Serve one response, returning the host URL and the request it captured.
fn serve(response: String, content_type: &'static str) -> (String, thread::JoinHandle<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind response server");
    let url = format!("http://{}", listener.local_addr().expect("server address"));
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut request_line = String::new();
        reader.read_line(&mut request_line).expect("read request line");
        let mut headers = Vec::new();
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request headers");
            if line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_owned();
                let value = value.trim().to_owned();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().expect("request content length");
                }
                headers.push((name, value));
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).expect("read request body");
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )
        .expect("write response");
        Captured {
            request_line: request_line.trim_end().to_owned(),
            headers,
            body: serde_json::from_slice(&body).expect("request body is JSON"),
        }
    });
    (url, handle)
}

fn client(host: &str, model: &str) -> DefaultClient {
    let config = ClientConfigBuilder::new("test-key")
        .base_url(format!("{host}{PROJECT_PATH}"))
        .build();
    DefaultClient::new(config, Some(model)).expect("client construction")
}

fn request(model: &str) -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: model.to_owned(),
        messages: vec![Message::User(UserMessage {
            content: "Weather in Paris?".into(),
            ..Default::default()
        })],
        ..Default::default()
    }
}

fn sse(events: &[&str]) -> String {
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}

#[tokio::test]
async fn claude_chat_uses_the_anthropic_publisher_and_body() {
    let response = json!({
        "id": "msg_vertex_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [
            {"type": "thinking", "thinking": "Need the weather.", "signature": "sig-vertex"},
            {"type": "text", "text": "Checking."},
            {"type": "tool_use", "id": "toolu_01", "name": "get_weather", "input": {"city": "Paris"}}
        ],
        "stop_reason": "tool_use",
        "usage": {
            "input_tokens": 10,
            "cache_creation_input_tokens": 100,
            "cache_read_input_tokens": 200,
            "output_tokens": 7
        }
    });
    let (host, server) = serve(response.to_string(), "application/json");
    let model = CLAUDE_MODEL;
    let client = client(&host, model);

    let mut req = request(model);
    req.extra_body = Some(json!({"tools": [{"type": "computer_20250124", "name": "computer"}]}));
    let reply = client.chat(req).await.expect("chat succeeds");
    let captured = server.join().expect("response server completed");

    assert_eq!(
        captured.path(),
        "/v1/projects/test-project/locations/us-central1/publishers/anthropic/models/claude-sonnet-4-5:rawPredict"
    );
    assert_eq!(captured.body["anthropic_version"], "vertex-2023-10-16");
    assert!(
        captured.body.get("model").is_none(),
        "Vertex names the model in the URL: {}",
        captured.body
    );
    assert_eq!(captured.header("anthropic-beta"), Some("computer-use-2025-01-24"));

    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Checking."));
    assert_eq!(
        reply.choices[0].message.reasoning_content.as_deref(),
        Some("Need the weather.")
    );
    assert_eq!(
        reply.choices[0]
            .message
            .thinking_blocks
            .as_ref()
            .expect("thinking blocks")[0]
            .signature
            .as_deref(),
        Some("sig-vertex")
    );
    assert_eq!(
        reply.choices[0].message.tool_calls.as_ref().expect("tool calls")[0]
            .function
            .name,
        "get_weather"
    );
    let usage = reply.usage.expect("usage");
    assert_eq!(
        (usage.prompt_tokens, usage.completion_tokens, usage.total_tokens),
        (310, 7, 317)
    );
}

#[tokio::test]
async fn claude_stream_uses_stream_raw_predict_and_merges_split_usage() {
    let body = sse(&[
        r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":200,"output_tokens":0}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Need the weather."}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-vertex"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01","name":"get_weather"}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"city\":\"Paris\"}"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Checking."}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
        r#"{"type":"message_stop"}"#,
    ]);
    let (host, server) = serve(body, "text/event-stream");
    let model = CLAUDE_MODEL;
    let client = client(&host, model);

    let stream = client.chat_stream(request(model)).await.expect("stream opens");
    let reply = ChatStreamAccumulator::collect_response(stream)
        .await
        .expect("stream completes");
    let captured = server.join().expect("response server completed");

    assert_eq!(
        captured.path(),
        "/v1/projects/test-project/locations/us-central1/publishers/anthropic/models/claude-sonnet-4-5:streamRawPredict"
    );
    assert_eq!(captured.body["anthropic_version"], "vertex-2023-10-16");
    assert!(
        captured.body.get("model").is_none(),
        "Vertex names the model in the URL"
    );
    assert_eq!(
        captured.body.get("stream"),
        Some(&json!(true)),
        "streamRawPredict requires stream in the body"
    );

    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Checking."));
    assert_eq!(
        reply.choices[0]
            .message
            .thinking_blocks
            .as_ref()
            .expect("thinking blocks")[0]
            .signature
            .as_deref(),
        Some("sig-vertex")
    );
    let tool_call = &reply.choices[0].message.tool_calls.as_ref().expect("tool calls")[0];
    assert_eq!(tool_call.function.name, "get_weather");
    assert_eq!(
        serde_json::from_str::<Value>(&tool_call.function.arguments).expect("arguments"),
        json!({"city": "Paris"})
    );
    let usage = reply.usage.expect("merged usage");
    assert_eq!(
        (usage.prompt_tokens, usage.completion_tokens, usage.total_tokens),
        (310, 7, 317)
    );
    assert_eq!(
        usage
            .prompt_tokens_details
            .as_ref()
            .expect("cache details")
            .cached_tokens,
        200
    );
}

#[tokio::test]
async fn gemini_chat_on_vertex_keeps_the_google_publisher_route() {
    let response = json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "Hello"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5, "totalTokenCount": 15}
    });
    let (host, server) = serve(response.to_string(), "application/json");
    let model = GEMINI_MODEL;
    let client = client(&host, model);

    let reply = client.chat(request(model)).await.expect("chat succeeds");
    let captured = server.join().expect("response server completed");

    assert_eq!(
        captured.path(),
        "/v1/projects/test-project/locations/us-central1/publishers/google/models/gemini-2.0-flash:generateContent"
    );
    assert!(captured.body.get("anthropic_version").is_none());
    assert!(
        captured.body.get("contents").is_some(),
        "Gemini body kept: {}",
        captured.body
    );
    assert_eq!(reply.choices[0].message.text().as_deref(), Some("Hello"));
}

#[tokio::test]
async fn gemini_stream_on_vertex_keeps_alt_sse() {
    let body = sse(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hello"}]}}]}"#,
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":""}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}}"#,
    ]);
    let (host, server) = serve(body, "text/event-stream");
    let model = GEMINI_MODEL;
    let client = client(&host, model);

    let stream = client.chat_stream(request(model)).await.expect("stream opens");
    let chunks = stream.collect::<Vec<_>>().await;
    let captured = server.join().expect("response server completed");

    assert!(chunks.iter().all(Result::is_ok), "Gemini stream parses: {chunks:?}");
    assert_eq!(
        captured.path(),
        "/v1/projects/test-project/locations/us-central1/publishers/google/models/gemini-2.0-flash:streamGenerateContent?alt=sse"
    );
    assert!(captured.body.get("anthropic_version").is_none());
}
