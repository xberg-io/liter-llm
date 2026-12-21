use serde_json::json;
use serial_test::serial;

use super::tests::provider;
use crate::provider::Provider;

#[test]
#[serial(bedrock_env)]
fn transform_request_titan_embedding_input_is_not_mangled_into_empty_messages() {
    // ~keep Regression test: before the embed/chat branch, `transform_request`
    // ~keep unconditionally rebuilt the body as `{"messages": []}` for any request,
    // ~keep silently discarding an embedding request's `input` entirely.
    let p = provider();
    let mut body = json!({
        "model": "amazon.titan-embed-text-v1",
        "input": "hello world"
    });

    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["inputText"], "hello world");
    assert!(
        body.get("messages").is_none(),
        "embedding body must not gain a messages field"
    );
}

/// Titan's synchronous invoke takes one input, but OpenAI's contract is that
/// `data[]` parallels `input[]`. Quietly embedding only the first text would
/// hand back one vector for an N-element batch — misaligned embeddings that
/// surface much later as bad retrieval, not as an error. Reject instead.
#[test]
#[serial(bedrock_env)]
fn transform_request_titan_embedding_batch_input_is_rejected_not_truncated() {
    let p = provider();
    let mut body = json!({
        "model": "amazon.titan-embed-text-v2:0",
        "input": ["first", "second"]
    });

    let err = p
        .transform_request(&mut body)
        .expect_err("a batched Titan embedding request must be rejected, not silently truncated");

    assert_eq!(err.status_code(), 400);
    assert!(
        err.to_string().contains("single input per call"),
        "the error must explain the single-input limit, got: {err}"
    );
}

#[test]
#[serial(bedrock_env)]
fn transform_request_titan_embedding_single_element_array_is_accepted() {
    let p = provider();
    let mut body = json!({
        "model": "amazon.titan-embed-text-v2:0",
        "input": ["only"]
    });

    p.transform_request(&mut body)
        .expect("a single-element batch is within Titan's one-input limit");

    assert_eq!(body["inputText"], "only");
}

#[test]
#[serial(bedrock_env)]
fn transform_request_embedding_multimodal_input_is_rejected() {
    let p = provider();
    let mut body = json!({
        "model": "amazon.titan-embed-text-v2:0",
        "input": [{"type": "image_url", "image_url": {"url": "https://example.com/image.png"}}]
    });

    let error = p
        .transform_request(&mut body)
        .expect_err("multimodal input should be rejected");
    assert_eq!(error.status_code(), 400);
    assert!(error.to_string().contains("text input only"));
}

#[test]
#[serial(bedrock_env)]
fn transform_request_cohere_embedding_maps_to_texts_and_input_type() {
    let p = provider();
    let mut body = json!({
        "model": "cohere.embed-english-v3",
        "input": ["one", "two"]
    });

    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let texts = body["texts"].as_array().expect("texts should be an array");
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[0], "one");
    assert_eq!(texts[1], "two");
    assert_eq!(body["input_type"], "search_document");
}

#[test]
#[serial(bedrock_env)]
fn transform_request_unknown_embedding_model_is_rejected() {
    let p = provider();
    let mut body = json!({
        "model": "unknown-vendor.embed-v1",
        "input": "hello"
    });

    let err = p.transform_request(&mut body).unwrap_err();
    assert!(
        err.to_string().contains("unsupported Bedrock embedding model"),
        "got: {err}"
    );
}

/// Regression guard: the embed/chat dispatch must only trigger for
/// input-without-messages bodies. A normal chat body (messages present) must
/// still go through the unchanged Converse transform.
#[test]
#[serial(bedrock_env)]
fn transform_request_chat_path_unaffected_by_embedding_branch() {
    let p = provider();
    let mut body = json!({
        "model": "anthropic.claude-3-sonnet",
        "messages": [{"role": "user", "content": "Hello!"}]
    });

    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["text"], "Hello!");
    assert!(body.get("inputText").is_none());
}

#[test]
#[serial(bedrock_env)]
fn transform_response_titan_embedding_response_normalized() {
    let p = provider();
    let mut body = json!({
        "embedding": [0.1, 0.2, 0.3],
        "inputTextTokenCount": 4
    });

    p.transform_response(&mut body)
        .expect("transform_response should not fail");

    assert_eq!(body["object"], "list");
    assert_eq!(body["data"][0]["embedding"], json!([0.1, 0.2, 0.3]));
    assert_eq!(body["data"][0]["index"], 0);
    assert_eq!(body["usage"]["prompt_tokens"], 4);
}

#[test]
#[serial(bedrock_env)]
fn transform_response_cohere_embedding_response_normalized() {
    let p = provider();
    let mut body = json!({
        "embeddings": [[0.1, 0.2], [0.3, 0.4]],
        "id": "abc",
        "response_type": "embeddings_floats",
        "texts": ["one", "two"]
    });

    p.transform_response(&mut body)
        .expect("transform_response should not fail");

    let data = body["data"].as_array().expect("data should be an array");
    assert_eq!(data.len(), 2);
    assert_eq!(data[0]["embedding"], json!([0.1, 0.2]));
    assert_eq!(data[1]["embedding"], json!([0.3, 0.4]));
    assert_eq!(data[1]["index"], 1);
}

/// Bedrock keeps the default embedding reply hook, which must run `transform_response`:
/// a Titan reply has no `data` list until that step rebuilds it.
/// Revert line: make the default `transform_embedding_response` in `provider/mod.rs`
/// return `Ok(())` to make this test fail.
#[test]
#[serial(bedrock_env)]
fn transform_embedding_response_rebuilds_a_titan_reply_through_the_default_hook() {
    let p = provider();
    let mut body = json!({
        "embedding": [0.1, 0.2, 0.3],
        "inputTextTokenCount": 4
    });

    p.transform_embedding_response(&mut body, "bedrock/amazon.titan-embed-text-v2:0")
        .expect("transform_embedding_response should not fail");

    assert_eq!(body["object"], "list");
    assert_eq!(body["data"][0]["embedding"], json!([0.1, 0.2, 0.3]));
    assert_eq!(body["usage"]["prompt_tokens"], 4);
    assert_eq!(body["model"], "", "the default hook does not fill the model");
    assert!(body.get("embedding").is_none());
}

/// Regression guard: a normal chat response (no `embedding`/`embeddings` key)
/// must still go through the unchanged Converse response transform.
#[test]
#[serial(bedrock_env)]
fn transform_response_chat_path_unaffected_by_embedding_branch() {
    let p = provider();
    let mut body = json!({
        "requestId": "req-456",
        "stopReason": "end_turn",
        "output": {
            "message": {
                "role": "assistant",
                "content": [{"text": "hi"}]
            }
        },
        "usage": {"inputTokens": 1, "outputTokens": 1}
    });

    p.transform_response(&mut body)
        .expect("transform_response should not fail");

    assert_eq!(body["object"], "chat.completion");
    assert!(body.get("data").is_none());
}
