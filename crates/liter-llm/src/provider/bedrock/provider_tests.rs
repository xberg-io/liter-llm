//! Coverage for model routing, URL building, stream parsing, embeddings and signing.

use serde_json::json;

use serial_test::serial;

use super::*;
use crate::provider::Provider;
use crate::types::chat::FinishReason;

use super::tests::provider;

#[test]
#[serial(bedrock_env)]
fn strip_model_prefix() {
    let p = provider();
    assert_eq!(p.strip_model_prefix("bedrock/anthropic.claude-3"), "anthropic.claude-3");
    assert_eq!(p.strip_model_prefix("anthropic.claude-3"), "anthropic.claude-3");
}

#[test]
#[serial(bedrock_env)]
fn matches_model() {
    let p = provider();
    assert!(p.matches_model("bedrock/anthropic.claude-3"));
    assert!(!p.matches_model("anthropic.claude-3"));
    assert!(!p.matches_model("gpt-4"));
}

#[test]
#[serial(bedrock_env)]
fn stream_format_is_eventstream() {
    let p = provider();
    assert_eq!(p.stream_format(), StreamFormat::AwsEventStream);
}

#[test]
#[serial(bedrock_env)]
fn build_stream_url_chat_completions() {
    // ~keep SAFETY: env vars are process-global; `#[serial(bedrock_env)]` ensures no parallel mutation.
    unsafe { std::env::remove_var("BEDROCK_CROSS_REGION") };
    let p = provider();
    let url = p.build_stream_url("/chat/completions", "anthropic.claude-3-sonnet-20240229-v1:0");
    assert_eq!(
        url,
        "https://bedrock-runtime.us-east-1.amazonaws.com/model/anthropic.claude-3-sonnet-20240229-v1%3A0/converse-stream"
    );
}

#[test]
#[serial(bedrock_env)]
fn build_stream_url_non_chat_falls_back() {
    let p = provider();
    let url = p.build_stream_url("/embeddings", "amazon.titan-embed-text-v1");
    assert_eq!(
        url,
        "https://bedrock-runtime.us-east-1.amazonaws.com/model/amazon.titan-embed-text-v1/invoke"
    );
}

#[test]
fn parse_stream_event_message_start() {
    let chunk = parse_bedrock_stream_event("messageStart", r#"{"role":"assistant"}"#)
        .expect("parse should not fail")
        .expect("should yield a chunk");
    assert_eq!(chunk.choices[0].delta.role.as_deref(), Some("assistant"));
}

#[test]
fn parse_stream_event_text_delta() {
    let chunk = parse_bedrock_stream_event(
        "contentBlockDelta",
        r#"{"contentBlockIndex":0,"delta":{"text":"Hello world"}}"#,
    )
    .expect("parse should not fail")
    .expect("should yield a chunk");
    assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("Hello world"));
}

#[test]
fn parse_stream_event_tool_use_start() {
    let chunk = parse_bedrock_stream_event(
        "contentBlockStart",
        r#"{"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"call_123","name":"get_weather"}}}"#,
    )
    .expect("parse should not fail")
    .expect("should yield a chunk");
    let tc = &chunk.choices[0]
        .delta
        .tool_calls
        .as_ref()
        .expect("tool_calls should be present")[0];
    assert_eq!(tc.id.as_deref(), Some("call_123"));
    assert_eq!(
        tc.function
            .as_ref()
            .expect("function should be present")
            .name
            .as_deref(),
        Some("get_weather")
    );
}

#[test]
fn parse_stream_event_tool_use_input_delta() {
    let chunk = parse_bedrock_stream_event(
        "contentBlockDelta",
        r#"{"contentBlockIndex":0,"delta":{"toolUse":{"input":"{\"city\":\"Berlin\"}"}}}"#,
    )
    .expect("parse should not fail")
    .expect("should yield a chunk");
    let tc = &chunk.choices[0]
        .delta
        .tool_calls
        .as_ref()
        .expect("tool_calls should be present")[0];
    assert_eq!(
        tc.function
            .as_ref()
            .expect("function should be present")
            .arguments
            .as_deref(),
        Some("{\"city\":\"Berlin\"}")
    );
}

#[test]
fn parse_stream_event_message_stop() {
    let chunk = parse_bedrock_stream_event("messageStop", r#"{"stopReason":"end_turn"}"#)
        .expect("parse should not fail")
        .expect("should yield a chunk");
    assert_eq!(chunk.choices[0].finish_reason, Some(FinishReason::Stop));
}

#[test]
fn parse_stream_event_message_stop_without_stop_reason_is_an_error() {
    let error =
        parse_bedrock_stream_event("messageStop", "{}").expect_err("a missing stopReason must not pass as end_turn");
    assert!(
        matches!(error, crate::error::LiterLlmError::Streaming { .. }),
        "got {error:?}"
    );
}

#[test]
fn parse_stream_event_metadata_usage() {
    let chunk = parse_bedrock_stream_event("metadata", r#"{"usage":{"inputTokens":42,"outputTokens":10}}"#)
        .expect("parse should not fail")
        .expect("should yield a chunk");
    let usage = chunk.usage.expect("usage should be present");
    assert_eq!(usage.prompt_tokens, 42);
    assert_eq!(usage.completion_tokens, 10);
}

#[test]
fn parse_stream_event_metadata_usage_reports_cache_tokens() {
    let chunk = parse_bedrock_stream_event(
        "metadata",
        r#"{"usage":{"inputTokens":3,"outputTokens":8,"cacheReadInputTokens":5116,"cacheWriteInputTokens":40}}"#,
    )
    .expect("parse should not fail")
    .expect("should yield a chunk");
    let usage = chunk.usage.expect("usage should be present");
    // ~keep `inputTokens` excludes cached tokens, so the prompt count is the sum.
    assert_eq!(usage.prompt_tokens, 5159);
    assert_eq!(usage.completion_tokens, 8);
    assert_eq!(usage.total_tokens, 5167);
    let details = usage
        .prompt_tokens_details
        .expect("cache counts should reach the prompt details");
    assert_eq!(details.cached_tokens, 5116);
    assert_eq!(details.cache_creation_tokens, 40);
}

/// Only the families AWS documents for explicit prompt caching may receive typed
/// `cache_control` markers; everything else rejects a `cachePoint` at runtime.
#[test]
#[serial(bedrock_env)]
fn accepts_cache_control_for_the_cache_capable_families_only() {
    let p = provider();
    for model in [
        "anthropic.claude-sonnet-4-5-20250929-v1:0",
        "us.anthropic.claude-3-7-sonnet-20250219-v1:0",
        "eu.anthropic.claude-3-5-sonnet-20241022-v2:0",
        "amazon.nova-pro-v1:0",
    ] {
        assert!(
            p.accepts_cache_control_for(model),
            "{model} should accept cache_control"
        );
    }
    for model in [
        "anthropic.claude-3-haiku-20240307-v1:0",
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        "amazon.titan-text-express-v1",
        "meta.llama3-1-70b-instruct-v1:0",
    ] {
        assert!(
            !p.accepts_cache_control_for(model),
            "{model} should not receive cache_control"
        );
    }
}

#[test]
fn parse_stream_event_content_block_stop_returns_none() {
    let result =
        parse_bedrock_stream_event("contentBlockStop", r#"{"contentBlockIndex":0}"#).expect("parse should not fail");
    assert!(result.is_none());
}

#[test]
fn parse_stream_event_unknown_returns_none() {
    let result = parse_bedrock_stream_event("futureEventType", r#"{}"#).expect("parse should not fail");
    assert!(result.is_none());
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_low() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Think step by step."}],
        "reasoning_effort": "low",
        "max_tokens": 1000
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let amf = &body["additionalModelRequestFields"];
    assert_eq!(amf["thinking"]["type"], "enabled");
    assert_eq!(amf["thinking"]["budget_tokens"], 1024);
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_medium() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Think."}],
        "reasoning_effort": "medium"
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["additionalModelRequestFields"]["thinking"]["budget_tokens"], 4096);
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_high() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Think hard."}],
        "reasoning_effort": "high"
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["additionalModelRequestFields"]["thinking"]["budget_tokens"], 16384);
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_minimal() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Think minimally."}],
        "reasoning_effort": "minimal"
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["additionalModelRequestFields"]["thinking"]["budget_tokens"], 1024);
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_xhigh() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Think very hard."}],
        "reasoning_effort": "xhigh"
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["additionalModelRequestFields"]["thinking"]["budget_tokens"], 24576);
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_max() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Think maximally."}],
        "reasoning_effort": "max"
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["additionalModelRequestFields"]["thinking"]["budget_tokens"], 32768);
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_none_disables_thinking() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "No thinking."}],
        "reasoning_effort": "none"
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let thinking = &body["additionalModelRequestFields"]["thinking"];
    assert_eq!(thinking["type"], "disabled");
    assert!(
        thinking.get("budget_tokens").is_none(),
        "a disabled thinking block carries no budget"
    );
}

#[test]
#[serial(bedrock_env)]
fn transform_request_reasoning_effort_none_uses_low_adaptive_thinking() {
    let p = provider();
    for model in ["claude-opus-5-5", "claude-fable-5-1"] {
        let mut body = json!({
            "model": model,
            "messages": [{"role": "user", "content": "Hello."}],
            "reasoning_effort": "none"
        });
        p.transform_request(&mut body).expect("transform request");
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}}),
            "{model}"
        );
    }
}

#[test]
#[serial(bedrock_env)]
fn transform_request_no_reasoning_effort_omits_amf() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hi"}]
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert!(body.get("additionalModelRequestFields").is_none());
}

#[test]
#[serial(bedrock_env)]
fn transform_request_document_content_part() {
    let p = provider();
    let mut body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Summarize this document."},
                {
                    "type": "document",
                    "document": {
                        "data": "JVBERi0xLjQ=",
                        "media_type": "application/pdf"
                    }
                }
            ]
        }]
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let content = body["messages"][0]["content"]
        .as_array()
        .expect("content should be an array");
    assert_eq!(content.len(), 2);

    assert_eq!(content[0]["text"], "Summarize this document.");

    let doc = &content[1]["document"];
    assert_eq!(doc["name"], "doc");
    assert_eq!(doc["format"], "pdf");
    assert_eq!(doc["source"]["bytes"], "JVBERi0xLjQ=");
}

#[test]
#[serial(bedrock_env)]
fn typed_tool_result_error_maps_to_an_error_status() {
    let p = provider();
    let message = crate::types::Message::Tool(crate::types::ToolMessage {
        content: crate::types::UserContent::Text("boom".into()),
        tool_call_id: "call_1".into(),
        name: None,
        is_error: Some(true),
    });
    let mut body = json!({"model": "anthropic.claude-3-sonnet-20240229-v1:0", "messages": [message]});
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["messages"][0]["content"][0]["toolResult"]["status"], "error");
}

#[test]
#[serial(bedrock_env)]
fn transform_request_document_csv_format() {
    let p = provider();
    let mut body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "document",
                    "document": {
                        "data": "Y29sMSxjb2wy",
                        "media_type": "text/csv"
                    }
                }
            ]
        }]
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let doc = &body["messages"][0]["content"][0]["document"];
    assert_eq!(doc["format"], "csv");
}

#[test]
#[serial(bedrock_env)]
fn transform_request_guardrails() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hello"}],
        "extra_body": {
            "guardrailConfig": {
                "guardrailIdentifier": "my-guardrail-id",
                "guardrailVersion": "DRAFT",
                "trace": "enabled"
            }
        }
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let gc = &body["guardrailConfig"];
    assert_eq!(gc["guardrailIdentifier"], "my-guardrail-id");
    assert_eq!(gc["guardrailVersion"], "DRAFT");
    assert_eq!(gc["trace"], "enabled");
}

#[test]
#[serial(bedrock_env)]
fn transform_request_no_guardrails_omits_config() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hello"}]
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert!(body.get("guardrailConfig").is_none());
}

#[test]
#[serial(bedrock_env)]
fn transform_request_tool_choice_modes_map_to_converse() {
    let p = provider();
    for (choice, expected) in [("auto", json!({"auto": {}})), ("required", json!({"any": {}}))] {
        let mut body = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{
                "type": "function",
                "function": {"name": "search", "parameters": {"type": "object"}}
            }],
            "tool_choice": choice
        });
        p.transform_request(&mut body)
            .expect("transform_request should not fail");

        assert_eq!(body["toolConfig"]["toolChoice"], expected, "{choice}");
    }
}

#[test]
#[serial(bedrock_env)]
fn transform_request_tool_choice_named_function_maps_to_converse_tool() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{
            "type": "function",
            "function": {"name": "search", "parameters": {"type": "object"}}
        }],
        "tool_choice": {"type": "function", "function": {"name": "search"}}
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["toolConfig"]["toolChoice"], json!({"tool": {"name": "search"}}));
}

/// Converse has no `none`, so the field is omitted and the tools stay: history may
/// hold `toolUse` blocks that need their definitions.
#[test]
#[serial(bedrock_env)]
fn transform_request_tool_choice_none_omits_tool_choice_and_keeps_tools() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{
            "type": "function",
            "function": {"name": "search", "parameters": {"type": "object"}}
        }],
        "tool_choice": "none"
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert!(body["toolConfig"].get("toolChoice").is_none());
    assert_eq!(
        body["toolConfig"]["tools"]
            .as_array()
            .expect("tools should be an array")
            .len(),
        1,
        "tools stay present for a history that holds toolUse blocks"
    );
}

#[test]
#[serial(bedrock_env)]
fn transform_request_extra_body_keys_are_carried_and_nested_objects_merged() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 100,
        "reasoning_effort": "low",
        "extra_body": {
            "top_k": 5,
            "inferenceConfig": {"topK": 7},
            "additionalModelRequestFields": {"top_k": 9},
            "guardrailConfig": {
                "guardrailIdentifier": "my-guardrail-id",
                "guardrailVersion": "DRAFT"
            }
        }
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["extra_body"]["top_k"], 5, "arbitrary keys stay carried");
    assert!(
        body["extra_body"].get("additionalModelRequestFields").is_none(),
        "a merged object must not be left for the root-level merge to replace it"
    );
    assert!(body["extra_body"].get("inferenceConfig").is_none());
    assert_eq!(body["inferenceConfig"]["maxTokens"], 100, "generated keys survive");
    assert_eq!(body["inferenceConfig"]["topK"], 7, "caller keys are merged in");
    assert_eq!(body["additionalModelRequestFields"]["thinking"]["budget_tokens"], 1024);
    assert_eq!(body["additionalModelRequestFields"]["top_k"], 9);
    assert_eq!(body["guardrailConfig"]["guardrailVersion"], "DRAFT");
}

/// Control: a request with neither `tool_choice` nor `extra_body` keeps today's
/// exact Converse shape, so the new mapping cannot leak fields into every request.
#[test]
#[serial(bedrock_env)]
fn transform_request_without_tool_choice_or_extra_body_keeps_the_current_shape() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 64,
        "temperature": 0.5,
        "tools": [{
            "type": "function",
            "function": {
                "name": "search",
                "description": "Search the web",
                "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
            }
        }]
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(
        body,
        json!({
            "messages": [{"role": "user", "content": [{"text": "hi"}]}],
            "inferenceConfig": {"maxTokens": 64, "temperature": 0.5},
            "toolConfig": {"tools": [{
                "toolSpec": {
                    "name": "search",
                    "description": "Search the web",
                    "inputSchema": {
                        "json": {"type": "object", "properties": {"query": {"type": "string"}}}
                    }
                }
            }]}
        })
    );
}

#[test]
#[serial(bedrock_env)]
fn transform_request_json_object_response_format() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Give me JSON."}],
        "response_format": {"type": "json_object"}
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let system = body["system"].as_array().expect("system should be an array");
    let has_json_instruction = system
        .iter()
        .any(|s| s["text"].as_str().unwrap_or("").contains("valid JSON"));
    assert!(has_json_instruction, "should inject JSON instruction in system");
}

#[test]
#[serial(bedrock_env)]
fn transform_request_json_schema_response_format() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "Give me structured data."}],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "my_schema",
                "schema": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"}
                    }
                }
            }
        }
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    let system = body["system"].as_array().expect("system should be an array");
    let json_instruction = system
        .iter()
        .find(|s| s["text"].as_str().unwrap_or("").contains("valid JSON"))
        .expect("JSON instruction block should be present");
    let text = json_instruction["text"].as_str().expect("text should be a string");
    assert!(
        text.contains("conforms to this schema"),
        "should include schema reference: {text}"
    );
    assert!(text.contains("\"name\""), "should include the schema content: {text}");
}

#[test]
#[serial(bedrock_env)]
fn transform_request_text_response_format_no_injection() {
    let p = provider();
    let mut body = json!({
        "messages": [{"role": "user", "content": "hello"}],
        "response_format": {"type": "text"}
    });
    p.transform_request(&mut body)
        .expect("transform_request should not fail");

    assert!(body.get("system").is_none());
}

#[test]
#[serial(bedrock_env)]
fn apply_cross_region_prefix_when_set() {
    // ~keep SAFETY: env vars are process-global; `#[serial(bedrock_env)]` ensures no parallel mutation.
    unsafe { std::env::set_var("BEDROCK_CROSS_REGION", "us") };
    let result = super::apply_cross_region_prefix("anthropic.claude-3-sonnet-20240229-v1:0");
    assert_eq!(result, "us.anthropic.claude-3-sonnet-20240229-v1:0");
    unsafe { std::env::remove_var("BEDROCK_CROSS_REGION") };
}

#[test]
#[serial(bedrock_env)]
fn apply_cross_region_prefix_no_double_prefix() {
    // ~keep SAFETY: env vars are process-global; `#[serial(bedrock_env)]` ensures no parallel mutation.
    unsafe { std::env::set_var("BEDROCK_CROSS_REGION", "eu") };
    let result = super::apply_cross_region_prefix("eu.anthropic.claude-3-sonnet-20240229-v1:0");
    assert_eq!(
        result, "eu.anthropic.claude-3-sonnet-20240229-v1:0",
        "should not double-prefix"
    );
    unsafe { std::env::remove_var("BEDROCK_CROSS_REGION") };
}

#[test]
#[serial(bedrock_env)]
fn apply_cross_region_prefix_unset() {
    // ~keep SAFETY: env vars are process-global; `#[serial(bedrock_env)]` ensures no parallel mutation.
    unsafe { std::env::remove_var("BEDROCK_CROSS_REGION") };
    let result = super::apply_cross_region_prefix("anthropic.claude-3-sonnet-20240229-v1:0");
    assert_eq!(result, "anthropic.claude-3-sonnet-20240229-v1:0");
}

#[test]
fn reasoning_effort_budget_tokens() {
    assert_eq!(super::reasoning_effort_to_budget_tokens("minimal"), 1024);
    assert_eq!(super::reasoning_effort_to_budget_tokens("low"), 1024);
    assert_eq!(super::reasoning_effort_to_budget_tokens("medium"), 4096);
    assert_eq!(super::reasoning_effort_to_budget_tokens("high"), 16384);
    assert_eq!(super::reasoning_effort_to_budget_tokens("xhigh"), 24576);
    assert_eq!(super::reasoning_effort_to_budget_tokens("max"), 32768);
    assert_eq!(super::reasoning_effort_to_budget_tokens("unknown"), 4096);
}

#[test]
fn format_from_media_type_extraction() {
    assert_eq!(super::content::format_from_media_type("application/pdf"), "pdf");
    assert_eq!(super::content::format_from_media_type("text/csv"), "csv");
    assert_eq!(
        super::content::format_from_media_type(
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        ),
        "vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    assert_eq!(super::content::format_from_media_type("pdf"), "pdf");
}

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

#[test]
#[serial(bedrock_env)]
fn converse_uses_adaptive_thinking_for_modern_claude_models() {
    for model in [
        "us.anthropic.claude-opus-4-7-v1:0",
        "global.anthropic.claude-sonnet-5-5-v1:0",
    ] {
        let mut body = json!({
            "model": model,
            "messages": [{"role": "user", "content": "Think"}],
            "reasoning_effort": "low"
        });
        provider().transform_request(&mut body).unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}}),
            "{model}"
        );
    }
}

#[test]
#[serial(bedrock_env)]
fn converse_replays_signed_and_redacted_reasoning_in_order() {
    let blocks = json!([
        {"text": "Before"},
        {"reasoningContent": {"reasoningText": {"text": "Think", "signature": "sig"}}},
        {"toolUse": {"toolUseId": "tool-1", "name": "lookup", "input": {}}},
        {"reasoningContent": {"redactedContent": "YQ=="}}
    ]);
    let mut response = json!({"output": {"message": {"content": blocks}}, "stopReason": "tool_use"});
    let provider = provider();
    provider.transform_response(&mut response).unwrap();
    let assistant = response.pointer("/choices/0/message").unwrap();
    let mut request = json!({"messages": [
        {"role": "user", "content": "Look it up"},
        assistant,
        {"role": "tool", "tool_call_id": "tool-1", "content": "found"}
    ]});
    provider.transform_request(&mut request).unwrap();
    assert_eq!(request["messages"][1]["content"], blocks);
}

#[test]
#[serial(bedrock_env)]
fn converse_response_surfaces_reasoning_content() {
    let mut response = json!({"output": {"message": {"content": [
        {"reasoningContent": {"reasoningText": {"text": "First. ", "signature": "sig"}}},
        {"reasoningContent": {"redactedContent": "YQ=="}},
        {"text": "Answer"},
        {"reasoningContent": {"reasoningText": {"text": "Second.", "signature": "sig-2"}}}
    ]}}, "stopReason": "end_turn"});
    provider().transform_response(&mut response).unwrap();
    assert_eq!(response["choices"][0]["message"]["reasoning_content"], "First. Second.");

    let mut response = json!({"output": {"message": {"content": [
        {"reasoningContent": {"redactedContent": "YQ=="}},
        {"text": "Answer"}
    ]}}, "stopReason": "end_turn"});
    provider().transform_response(&mut response).unwrap();
    assert!(response["choices"][0]["message"].get("reasoning_content").is_none());
}
