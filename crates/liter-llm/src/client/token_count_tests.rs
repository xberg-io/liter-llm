//! Vertex AI `countTokens`: the request on the wire, and every way the count is refused.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use secrecy::SecretString;
use serde_json::{Value, json};
use serial_test::serial;

use super::*;
use crate::auth::StaticTokenProvider;
use crate::client::config::ClientConfigBuilder;
use crate::http::transport::{HttpTransport, TransportBody, TransportError, TransportFuture, TransportResponse};
use crate::provider::{OutboundPolicy, set_outbound_policy};

const BASE_URL: &str = "http://transport.invalid/v1/projects/p1/locations/europe-west4";

const COUNT_REPLY: &str =
    r#"{"totalTokens":31,"totalBillableCharacters":96,"promptTokensDetails":[{"modality":"TEXT","tokenCount":31}]}"#;

const DENIED_REPLY: &str =
    r#"{"error":{"code":403,"message":"Permission denied on the publisher model","status":"PERMISSION_DENIED"}}"#;

/// The parts of a request a test inspects.
#[derive(Clone, Debug)]
struct Recorded {
    uri: String,
    authorization: Option<String>,
    body: Value,
}

/// Answers every request with one scripted reply and records what was sent.
struct Scripted {
    status: u16,
    reply: &'static str,
    recorded: Mutex<Vec<Recorded>>,
}

impl Scripted {
    fn new(status: u16, reply: &'static str) -> Arc<Self> {
        Arc::new(Self {
            status,
            reply,
            recorded: Mutex::new(Vec::new()),
        })
    }

    fn recorded(&self) -> Vec<Recorded> {
        self.recorded.lock().expect("transport lock").clone()
    }
}

impl HttpTransport for Scripted {
    fn execute<'a>(
        &'a self,
        request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        Box::pin(async move {
            self.recorded.lock().expect("transport lock").push(Recorded {
                uri: request.uri().to_string(),
                authorization: request
                    .headers()
                    .get(::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
                body: serde_json::from_slice(request.body()).expect("a JSON request body"),
            });
            let mut response =
                ::http::Response::new(TransportBody::from_bytes(Bytes::from_static(self.reply.as_bytes())));
            *response.status_mut() = ::http::StatusCode::from_u16(self.status).expect("valid status");
            Ok(response)
        })
    }
}

fn client(hint: &str, transport: Arc<Scripted>) -> DefaultClient {
    set_outbound_policy(OutboundPolicy::Off);
    let token = StaticTokenProvider::new(SecretString::from("vertex-token".to_owned()));
    let config = ClientConfigBuilder::new("")
        .base_url(BASE_URL)
        .load_env(false)
        .credential_provider(Arc::new(token))
        .http_transport(transport)
        .build();
    DefaultClient::new(config, Some(hint)).expect("client construction")
}

fn request(model: &str, extra_body: Option<Value>) -> ChatCompletionRequest {
    let mut request: ChatCompletionRequest = serde_json::from_value(json!({
        "model": model,
        "messages": [
            {"role": "system", "content": "Answer briefly."},
            {"role": "user", "content": "What is the weather in Oslo?"}
        ],
        "max_tokens": 64,
        "temperature": 0.5,
        "tools": [{"type": "function", "function": {
            "name": "get_weather",
            "description": "Look up weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        }}],
        "tool_choice": "auto"
    }))
    .expect("a valid chat request");
    request.extra_body = extra_body;
    request
}

fn safety_settings() -> Value {
    json!({"safety_settings": [{"category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_NONE"}]})
}

#[tokio::test]
#[serial(outbound_policy)]
async fn counts_the_generation_payload_without_generating() {
    let transport = Scripted::new(200, COUNT_REPLY);
    let client = client("vertex_ai/gemini-2.5-flash", transport.clone());

    let count = client
        .count_provider_tokens(request("vertex_ai/gemini-2.5-flash", Some(safety_settings())))
        .await
        .expect("the provider counts the request");

    assert_eq!(count.provider, "vertex_ai");
    assert_eq!(count.model, "gemini-2.5-flash");
    assert_eq!(count.total_tokens, 31);
    assert_eq!(count.total_billable_characters, Some(96));

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1, "only the count request is sent: {recorded:?}");
    assert_eq!(
        recorded[0].uri,
        format!("{BASE_URL}/publishers/google/models/gemini-2.5-flash:countTokens")
    );
    assert_eq!(recorded[0].authorization.as_deref(), Some("Bearer vertex-token"));
    assert_eq!(
        recorded[0].body,
        json!({
            "contents": [{"role": "user", "parts": [{"text": "What is the weather in Oslo?"}]}],
            "systemInstruction": {"parts": [{"text": "Answer briefly."}]},
            "generationConfig": {"maxOutputTokens": 64, "temperature": 0.5},
            "tools": [{"functionDeclarations": [{
                "name": "get_weather",
                "description": "Look up weather",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
            }]}]
        })
    );
}

#[tokio::test]
#[serial(outbound_policy)]
async fn count_body_is_the_generation_body_without_the_fields_count_tokens_rejects() {
    let transport = Scripted::new(200, COUNT_REPLY);
    let client = client("vertex_ai/gemini-2.5-flash", transport.clone());
    let chat = request("vertex_ai/gemini-2.5-flash", Some(safety_settings()));

    // ~keep The scripted reply is not a generation reply; only the request matters here.
    let _ = client.chat(chat.clone()).await;
    client.count_provider_tokens(chat).await.expect("count");

    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 2);
    let mut generation = recorded[0].body.clone();
    let fields = generation.as_object_mut().expect("an object body");
    assert!(fields.remove("toolConfig").is_some(), "generation sends toolConfig");
    assert!(
        fields.remove("safetySettings").is_some(),
        "generation sends safetySettings"
    );
    assert_eq!(recorded[1].body, generation);
    assert_eq!(recorded[1].authorization, recorded[0].authorization);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn unsupported_providers_and_models_are_refused_without_a_request() {
    for (hint, model) in [
        ("openai/gpt-4o", "openai/gpt-4o"),
        ("vertex_ai/claude-sonnet-4-5", "vertex_ai/claude-sonnet-4-5"),
        ("vertex_ai/meta/llama-4-maas", "vertex_ai/meta/llama-4-maas"),
        ("vertex_ai/text-embedding-005", "vertex_ai/text-embedding-005"),
    ] {
        let transport = Scripted::new(200, COUNT_REPLY);
        let client = client(hint, transport.clone());

        let error = client
            .count_provider_tokens(request(model, None))
            .await
            .expect_err("no provider count for this route");

        assert!(
            matches!(error, LiterLlmError::EndpointNotSupported { .. }),
            "{model}: {error:?}"
        );
        assert!(transport.recorded().is_empty(), "{model} must send nothing");
    }
}

#[tokio::test]
#[serial(outbound_policy)]
async fn cached_content_is_refused_because_the_count_would_omit_it() {
    let transport = Scripted::new(200, COUNT_REPLY);
    let client = client("vertex_ai/gemini-2.5-flash", transport.clone());
    let cached = json!({"cached_content": "projects/p1/locations/europe-west4/cachedContents/c1"});

    let error = client
        .count_provider_tokens(request("vertex_ai/gemini-2.5-flash", Some(cached)))
        .await
        .expect_err("the count cannot include the cached tokens");

    assert!(
        matches!(error, LiterLlmError::BadRequest { status: 400, .. }),
        "{error:?}"
    );
    assert!(transport.recorded().is_empty());
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_denied_count_is_an_authentication_error() {
    let transport = Scripted::new(403, DENIED_REPLY);
    let client = client("vertex_ai/gemini-2.5-flash", transport.clone());

    let error = client
        .count_provider_tokens(request("vertex_ai/gemini-2.5-flash", None))
        .await
        .expect_err("the provider denies the count");

    assert!(
        matches!(
            &error,
            LiterLlmError::Authentication { status: 403, message, .. }
                if message.contains("Permission denied on the publisher model")
        ),
        "{error:?}"
    );
    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1, "no fallback to generation: {recorded:?}");
    assert!(recorded[0].uri.ends_with(":countTokens"), "{}", recorded[0].uri);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_reply_without_a_total_is_an_error_and_not_zero() {
    let transport = Scripted::new(200, "{}");
    let client = client("vertex_ai/gemini-2.5-flash", transport);

    let error = client
        .count_provider_tokens(request("vertex_ai/gemini-2.5-flash", None))
        .await
        .expect_err("a reply without totalTokens is not a count");

    assert!(matches!(error, LiterLlmError::Serialization { .. }), "{error:?}");
}
