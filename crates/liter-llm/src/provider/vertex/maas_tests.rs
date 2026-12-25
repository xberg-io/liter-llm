//! Publisher-qualified Vertex AI MaaS models use the OpenAI-compatible `endpoints/openapi` route.

use serde_json::json;

use super::VertexAiProvider;
use super::tests::provider;
use crate::provider::Provider;

const MODEL: &str = "meta/llama-4-scout-17b-16e-instruct-maas";

#[test]
fn maas_urls_follow_the_location_host_and_path() {
    let regional = provider();
    let global = VertexAiProvider::new("test-project", "global");

    assert_eq!(
        regional.build_url("/chat/completions", MODEL),
        "https://us-central1-aiplatform.googleapis.com/v1/projects/test-project/locations/us-central1\
         /endpoints/openapi/chat/completions"
    );
    assert_eq!(
        global.build_stream_url("/chat/completions", MODEL),
        "https://aiplatform.googleapis.com/v1/projects/test-project/locations/global\
         /endpoints/openapi/chat/completions"
    );
}

#[test]
fn only_a_single_publisher_segment_selects_the_maas_route() {
    for model in ["gemini-2.0-flash", "/model", "publisher/", "a/b/c"] {
        assert!(
            provider()
                .build_url("/chat/completions", model)
                .contains("/publishers/google/models/"),
            "{model}"
        );
    }
}

#[test]
fn maas_request_drops_the_fields_only_native_routes_read() {
    let mut body = json!({
        "model": MODEL,
        "max_tokens": 64,
        "messages": [
            {"role": "assistant", "content": "a", "thinking_blocks": [], "server_tool_blocks": [],
             "citations": [], "thought_signatures": ["s"]},
            {"role": "tool", "tool_call_id": "call_1", "content": "boom", "is_error": true}
        ]
    });

    provider().transform_request(&mut body).expect("MaaS request transform");

    assert_eq!(
        body,
        json!({
            "model": MODEL,
            "max_tokens": 64,
            "messages": [
                {"role": "assistant", "content": "a"},
                {"role": "tool", "tool_call_id": "call_1", "content": "boom"}
            ]
        })
    );
}

#[test]
fn maas_stream_error_event_is_an_error() {
    let error = provider()
        .parse_stream_event(r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#)
        .expect_err("error event");

    assert!(
        matches!(error, crate::error::LiterLlmError::RateLimited { .. }),
        "{error:?}"
    );
}

#[test]
fn maas_tool_schemas_use_the_openai_dialect_except_for_google_models() {
    let policy = |model| provider().tool_schema_policy(model);

    assert_eq!(policy(MODEL), Some(crate::provider::tool_schema::Policy::OPENAI));
    assert_eq!(
        policy("google/gemma-4-26b-a4b-it-maas"),
        Some(crate::provider::tool_schema::Policy::GEMINI)
    );
}
