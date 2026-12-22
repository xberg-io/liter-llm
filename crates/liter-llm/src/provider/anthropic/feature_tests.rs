//! Coverage for cache control, extended thinking, reasoning effort, beta headers,
//! document blocks, response formats and hosted tools.

use serde_json::json;

use super::*;

use super::tests::provider;

#[test]
fn chat_completions_path_is_messages() {
    assert_eq!(provider().chat_completions_path(), "/messages");
}

#[test]
fn transform_request_empty_messages_returns_error() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": []
    });
    let result = provider().transform_request(&mut body);
    assert!(result.is_err(), "empty messages should return an error");
}

#[test]
fn transform_request_sanitizes_tool_call_id() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "user", "content": "What is the weather?"},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_abc.123",
                "type": "function",
                "function": {"name": "get_weather", "arguments": "{}"}
            }]},
            {"role": "tool", "tool_call_id": "call_abc.123", "content": "Sunny"}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let tool_result_msg = messages
        .iter()
        .find(|m| m["role"] == "user" && m["content"][0]["type"] == "tool_result")
        .expect("tool_result message should be present");
    assert_eq!(tool_result_msg["content"][0]["tool_use_id"], "call_abc_123");
}

#[test]
fn transform_request_merges_consecutive_user_messages() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "user", "content": "First"},
            {"role": "user", "content": "Second"}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    let content = messages[0]["content"].as_array().expect("content should be an array");
    assert_eq!(content.len(), 2);
}

#[test]
fn transform_request_system_content_array_passed_through() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "system", "content": [
                {"type": "text", "text": "Block one"},
                {"type": "text", "text": "Block two"}
            ]},
            {"role": "user", "content": "Hello"}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let system = body["system"].as_array().expect("system should be an array");
    assert_eq!(system.len(), 2);
    assert_eq!(system[0]["text"], "Block one");
}

#[test]
fn transform_request_system_cache_control_propagated() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "system", "content": "Cached instructions", "cache_control": {"type": "ephemeral"}},
            {"role": "user", "content": "Hi"}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let system = body["system"].as_array().expect("system should be an array");
    assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
}

#[test]
fn transform_request_user_content_cache_control_propagated() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Cached text", "cache_control": {"type": "ephemeral"}}
            ]
        }]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let content = messages[0]["content"].as_array().expect("content should be an array");
    assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
}

#[test]
fn transform_request_tool_input_schema_type_normalized() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "tools": [{
            "type": "function",
            "function": {
                "name": "my_tool",
                "parameters": {"properties": {}}
            }
        }]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let tools = body["tools"].as_array().expect("tools should be an array");
    assert_eq!(tools[0]["input_schema"]["type"], "object");
}

#[test]
fn transform_request_max_completion_tokens_mapped() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "max_completion_tokens": 512
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["max_tokens"], json!(512u64));
    assert!(body.get("max_completion_tokens").is_none());
}

#[test]
fn transform_request_tool_result_content_array_preserved() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "user", "content": "Look"},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_img",
                "type": "function",
                "function": {"name": "get_image", "arguments": "{}"}
            }]},
            {"role": "tool", "tool_call_id": "call_img", "content": [
                {"type": "text", "text": "Here is the image"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,abc123"}}
            ]}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let tool_result_msg = messages
        .iter()
        .find(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_array()
                    .is_some_and(|c| c.first().is_some_and(|b| b["type"] == "tool_result"))
        })
        .expect("tool_result message with image should be present");
    let result_content = tool_result_msg["content"][0]["content"]
        .as_array()
        .expect("content should be an array");
    assert_eq!(result_content.len(), 2);
    assert_eq!(result_content[0]["type"], "text");
    assert_eq!(result_content[1]["type"], "image");
}

/// Asserts the exact serialized JSON shape of an Anthropic `tool_result` image
/// block, using the typed `Message`/`ToolMessage` API end to end (not a raw
/// JSON fixture) to prove the public Rust surface reaches the provider intact.
#[test]
fn transform_request_tool_result_image_part_maps_to_exact_anthropic_block() {
    use crate::types::{ContentPart, Message, ToolMessage, UserContent};

    let messages = vec![Message::Tool(ToolMessage {
        content: UserContent::Parts(vec![ContentPart::image_data_url("data:image/png;base64,abc123")]),
        tool_call_id: "call_img".into(),
        name: None,
        is_error: None,
    })];
    let mut body = serde_json::to_value(&messages).expect("messages must serialise");
    body = json!({"model": "claude-3-5-sonnet-20241022", "messages": body});

    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    let messages = body["messages"].as_array().expect("messages should be an array");
    assert_eq!(
        messages[0],
        json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_img",
                "content": [{
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "abc123"
                    }
                }]
            }]
        })
    );
}

#[test]
fn transform_request_tool_result_forwards_document_part_as_document_block() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{
            "role": "tool",
            "tool_call_id": "call_doc",
            "content": [{"type": "document", "document": {
                "data": "JVBERi0xLjQ=",
                "media_type": "application/pdf"
            }}]
        }]
    });

    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    let messages = body["messages"].as_array().expect("messages should be an array");
    let result_content = messages[0]["content"][0]["content"]
        .as_array()
        .expect("content should be an array");
    assert_eq!(result_content.len(), 1);
    assert_eq!(
        result_content[0],
        json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": "application/pdf",
                "data": "JVBERi0xLjQ="
            }
        })
    );
}

#[test]
fn transform_request_tool_result_audio_part_is_a_bad_request() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{
            "role": "tool",
            "tool_call_id": "call_audio",
            "content": [{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}]
        }]
    });
    let err = provider()
        .transform_request(&mut body)
        .expect_err("Anthropic has no audio block inside tool_result");
    assert!(
        matches!(err, crate::error::LiterLlmError::BadRequest { status: 400, .. }),
        "got: {err:?}"
    );
    let message = err.to_string();
    assert!(message.contains("Anthropic"), "got: {message}");
    assert!(message.contains("input_audio"), "got: {message}");
}

/// The exact prepared body of a tool result carrying all three parts Anthropic's
/// `tool_result.content` accepts, built through the typed public API.
#[test]
fn transform_request_tool_result_text_image_and_document_parts_map_to_exact_blocks() {
    use crate::types::{ContentPart, DocumentContent, Message, ToolMessage, UserContent};

    let messages = vec![Message::Tool(ToolMessage {
        content: UserContent::Parts(vec![
            ContentPart::text("Chart and source:"),
            ContentPart::image_data_url("data:image/png;base64,abc123"),
            ContentPart::Document {
                document: DocumentContent {
                    data: "JVBERi0xLjQ=".into(),
                    media_type: "application/pdf".into(),
                },
                cache_control: None,
            },
        ]),
        tool_call_id: "call_mix".into(),
        name: None,
        is_error: None,
    })];
    let messages = serde_json::to_value(&messages).expect("messages must serialise");
    let mut body = json!({"model": "claude-3-5-sonnet-20241022", "messages": messages});

    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(
        body["messages"][0],
        json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_mix",
                "content": [
                    {"type": "text", "text": "Chart and source:"},
                    {"type": "image", "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "abc123"
                    }},
                    {"type": "document", "source": {
                        "type": "base64",
                        "media_type": "application/pdf",
                        "data": "JVBERi0xLjQ="
                    }}
                ]
            }]
        })
    );
}

#[test]
fn transform_response_thinking_block_excluded_from_content() {
    let mut body = json!({
        "id": "msg_think",
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "Let me reason..."},
            {"type": "text", "text": "The answer is 42."}
        ],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 10, "output_tokens": 20}
    });
    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");
    let content = body["choices"][0]["message"]["content"]
        .as_str()
        .expect("content should be a string");
    assert!(
        !content.contains("Let me reason..."),
        "thinking blocks should be filtered out"
    );
    assert_eq!(content, "The answer is 42.");
    assert_eq!(body["choices"][0]["message"]["reasoning_content"], "Let me reason...");
}

#[test]
fn transform_response_multiple_thinking_blocks_are_concatenated_in_order() {
    let mut body = json!({
        "id": "msg_think_multi",
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "First, "},
            {"type": "text", "text": "Answer."},
            {"type": "thinking", "thinking": "then more."}
        ],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 10, "output_tokens": 20}
    });
    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");
    let message = &body["choices"][0]["message"];
    assert_eq!(message["content"], "Answer.", "text blocks stay in content, in order");
    assert_eq!(
        message["reasoning_content"], "First, then more.",
        "thinking blocks are concatenated in document order"
    );
}

#[test]
fn transform_response_thinking_only_yields_null_content() {
    let mut body = json!({
        "id": "msg_think_only",
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "Still working on it..."}
        ],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "max_tokens",
        "usage": {"input_tokens": 10, "output_tokens": 20}
    });
    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");
    let message = &body["choices"][0]["message"];
    assert!(
        message["content"].is_null(),
        "a thinking-only response must expose null content, not an empty string, got: {}",
        message["content"]
    );
    assert_eq!(message["reasoning_content"], "Still working on it...");
}

#[test]
fn transform_response_server_tool_use_is_not_a_tool_call() {
    let mut body = json!({
        "id": "msg_srv",
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "server_tool_use",
            "id": "srvtool_01",
            "name": "web_search",
            "input": {"query": "Rust programming"}
        }],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 5, "output_tokens": 5}
    });
    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");
    let message = &body["choices"][0]["message"];
    assert!(message.get("tool_calls").is_none(), "got: {message}");
    assert_eq!(message["server_tool_blocks"][0]["block"]["id"], "srvtool_01");
}

#[test]
fn transform_response_cache_tokens_counted_in_prompt() {
    let mut body = json!({
        "id": "msg_cache",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 100,
            "cache_creation_input_tokens": 50,
            "cache_read_input_tokens": 25,
            "output_tokens": 10
        }
    });
    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");
    assert_eq!(body["usage"]["prompt_tokens"], 175u64);
    assert_eq!(body["usage"]["completion_tokens"], 10u64);
    assert_eq!(body["usage"]["total_tokens"], 185u64);
    assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 25u64);
    assert_eq!(body["usage"]["prompt_tokens_details"]["cache_creation_tokens"], 50u64);
}

#[test]
fn transform_response_tool_only_no_empty_text_block_in_request() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "user", "content": "Call a tool"},
            {"role": "assistant", "tool_calls": [{
                "id": "call_xyz",
                "type": "function",
                "function": {"name": "my_fn", "arguments": "{}"}
            }]},
            {"role": "tool", "tool_call_id": "call_xyz", "content": "result"}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let assistant_msg = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message should be present");
    let blocks = assistant_msg["content"].as_array().expect("content should be an array");
    assert!(blocks.iter().all(|b| b["type"] != "text" || b["text"] != ""));
    assert!(blocks.iter().any(|b| b["type"] == "tool_use"));
}

#[test]
fn parse_stream_event_thinking_delta_routes_to_reasoning_content() {
    let event =
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"I am thinking..."}}"#;
    let result = provider()
        .parse_stream_event(event)
        .expect("parse_stream_event should not fail")
        .expect("thinking_delta should produce a chunk");
    let delta = &result.choices[0].delta;
    assert_eq!(delta.reasoning_content.as_deref(), Some("I am thinking..."));
    assert_eq!(delta.content, None, "thinking text must not leak into `content`");
}

#[test]
fn parse_stream_event_signature_delta_carries_no_visible_text() {
    let event = r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc123"}}"#;
    let chunk = provider()
        .parse_stream_event(event)
        .expect("parse_stream_event should not fail")
        .expect("signature_delta should produce a block fragment");
    let delta = &chunk.choices[0].delta;
    assert_eq!(delta.content, None, "the signature must not leak into `content`");
    assert_eq!(delta.reasoning_content, None, "the signature is not reasoning text");
}

#[test]
fn parse_stream_event_full_thinking_block_sequence_routes_text_to_reasoning_content() {
    let provider = provider();

    let start = r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#;
    let start_chunk = provider
        .parse_stream_event(start)
        .expect("parse_stream_event should not fail")
        .expect("thinking content_block_start should emit a block fragment");
    assert_eq!(start_chunk.choices[0].delta.reasoning_content, None);
    assert_eq!(start_chunk.choices[0].delta.content, None);

    let delta_one =
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}}"#;
    let chunk_one = provider
        .parse_stream_event(delta_one)
        .expect("parse_stream_event should not fail")
        .expect("thinking_delta should produce a chunk");
    assert_eq!(chunk_one.choices[0].delta.reasoning_content.as_deref(), Some("Let me "));
    assert_eq!(chunk_one.choices[0].delta.content, None);

    let delta_two =
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"reason."}}"#;
    let chunk_two = provider
        .parse_stream_event(delta_two)
        .expect("parse_stream_event should not fail")
        .expect("thinking_delta should produce a chunk");
    assert_eq!(chunk_two.choices[0].delta.reasoning_content.as_deref(), Some("reason."));
    assert_eq!(chunk_two.choices[0].delta.content, None);

    let signature = r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#;
    let signature_chunk = provider
        .parse_stream_event(signature)
        .expect("parse_stream_event should not fail")
        .expect("signature_delta should produce a block fragment");
    assert_eq!(signature_chunk.choices[0].delta.reasoning_content, None);

    let stop = r#"{"type":"content_block_stop","index":0}"#;
    assert!(
        provider
            .parse_stream_event(stop)
            .expect("parse_stream_event should not fail")
            .is_none()
    );

    let concatenated = format!(
        "{}{}",
        chunk_one.choices[0].delta.reasoning_content.as_deref().unwrap_or(""),
        chunk_two.choices[0].delta.reasoning_content.as_deref().unwrap_or("")
    );
    assert_eq!(concatenated, "Let me reason.");
}

#[test]
fn parse_stream_event_message_start_cache_tokens_in_usage() {
    let event = r#"{"type":"message_start","message":{"id":"msg_x","model":"claude-opus","content":[],"usage":{"input_tokens":100,"cache_creation_input_tokens":50,"cache_read_input_tokens":25,"output_tokens":0}}}"#;
    let chunk = provider()
        .parse_stream_event(event)
        .expect("parse_stream_event should not fail")
        .expect("expected chunk");
    let usage = chunk.usage.expect("usage should be present");
    assert_eq!(usage.prompt_tokens, 175);
    let details = usage.prompt_tokens_details.expect("cache details should be present");
    assert_eq!(details.cached_tokens, 25);
    assert_eq!(details.cache_creation_tokens, 50);
}

#[test]
fn sanitize_tool_call_id_replaces_invalid_chars() {
    assert_eq!(sanitize_tool_call_id("call.abc!123").as_ref(), "call_abc_123");
    assert_eq!(sanitize_tool_call_id("call-abc_123").as_ref(), "call-abc_123");
    assert_eq!(sanitize_tool_call_id("call abc").as_ref(), "call_abc");
    assert!(matches!(sanitize_tool_call_id("toolu_01abc"), Cow::Borrowed(_)));
    assert!(matches!(sanitize_tool_call_id("call.123"), Cow::Owned(_)));
}

#[test]
fn map_stop_reason_content_filter() {
    assert_eq!(map_stop_reason("content_filtered"), "content_filter");
    assert_eq!(map_stop_reason("refusal"), "content_filter");
}

#[test]
fn transform_request_reasoning_effort_low() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "Think about this"}],
        "reasoning_effort": "low"
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 1024);
    assert!(
        body.get("reasoning_effort").is_none(),
        "reasoning_effort should be removed"
    );
}

#[test]
fn transform_request_reasoning_effort_medium() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "Think about this"}],
        "reasoning_effort": "medium"
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 4096);
}

#[test]
fn transform_request_reasoning_effort_high() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "Think deeply"}],
        "reasoning_effort": "high"
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 16384);
}

#[test]
fn transform_request_reasoning_effort_minimal_maps_to_1024_budget_tokens() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "Quick answer"}],
        "reasoning_effort": "minimal"
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 1024);
}

#[test]
fn transform_request_reasoning_effort_max_maps_to_32768_budget_tokens() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "Think as hard as possible"}],
        "reasoning_effort": "max"
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 32768);
}

#[test]
fn transform_request_reasoning_effort_from_extra_body() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "Think"}],
        "extra_body": {"reasoning_effort": "high"}
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 16384);
}

#[test]
fn transform_request_reasoning_effort_none_disables_thinking() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "No thinking"}],
        "max_tokens": 100,
        "reasoning_effort": "none"
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "disabled");
    assert!(
        body["thinking"].get("budget_tokens").is_none(),
        "a disabled thinking block carries no budget"
    );
    assert_eq!(body["max_tokens"], 100, "max_tokens must not be raised for none");
    assert!(
        body.get("reasoning_effort").is_none(),
        "reasoning_effort should be removed"
    );
}

#[test]
fn transform_request_reasoning_effort_none_from_extra_body_disables_thinking() {
    let mut body = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{"role": "user", "content": "No thinking"}],
        "extra_body": {"reasoning_effort": "none"}
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["thinking"]["type"], "disabled");
}

fn transform_with_effort(model: &str, effort: &str) -> serde_json::Value {
    let mut body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Think"}],
        "max_tokens": 100,
        "reasoning_effort": effort
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    body
}

#[test]
fn transform_request_reasoning_effort_on_adaptive_models_sets_output_config_effort() {
    for model in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "claude-fable-5-1",
        "claude-mythos-5-1",
    ] {
        let body = transform_with_effort(model, "medium");
        assert_eq!(body["thinking"], json!({"type": "adaptive"}), "{model}");
        assert_eq!(body["output_config"]["effort"], "medium", "{model}");
        assert_eq!(
            body["max_tokens"], 100,
            "{model}: no budget, so max_tokens is not raised"
        );
        assert!(body.get("reasoning_effort").is_none(), "{model}");
    }
}

#[test]
fn transform_request_reasoning_effort_levels_map_to_anthropic_effort_levels() {
    for (effort, expected) in [
        ("minimal", "low"),
        ("low", "low"),
        ("medium", "medium"),
        ("high", "high"),
        ("xhigh", "xhigh"),
        ("max", "max"),
    ] {
        let body = transform_with_effort("claude-haiku-5-5", effort);
        assert_eq!(body["output_config"]["effort"], expected, "{effort}");
    }
}

#[test]
fn transform_request_reasoning_effort_keeps_budget_tokens_for_older_models() {
    for model in [
        "claude-haiku-4-5",
        "claude-haiku-4-5-20251001",
        "claude-sonnet-4-5",
        "claude-opus-4-1-20250805",
        "claude-3-7-sonnet-20250219",
        "claude-mythos-preview",
        "my-proxy-alias",
    ] {
        let body = transform_with_effort(model, "high");
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 16384}),
            "{model}"
        );
        assert!(body.get("output_config").is_none(), "{model}");
    }
}

#[test]
fn transform_request_reasoning_effort_none_on_sonnet_5_5_thinks_between_tools_only() {
    let body = transform_with_effort("claude-sonnet-5-5", "none");
    assert_eq!(body["thinking"], json!({"type": "between_tools"}));
    assert!(body.get("output_config").is_none());
}

#[test]
fn transform_request_reasoning_effort_none_uses_low_adaptive_thinking_when_required() {
    for model in [
        "claude-opus-5-5",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "claude-fable-5",
        "claude-fable-5-1",
        "claude-mythos-5",
        "claude-mythos-5-1",
        "claude-mythos-preview",
    ] {
        let body = transform_with_effort(model, "none");
        assert_eq!(body["thinking"], json!({"type": "adaptive"}), "{model}");
        assert_eq!(body["output_config"]["effort"], "low", "{model}");
        assert_eq!(body["max_tokens"], 100, "{model}");
        assert!(body.get("reasoning_effort").is_none(), "{model}");
    }
}

#[test]
fn transform_request_reasoning_effort_none_still_disables_thinking_on_opus_5() {
    let body = transform_with_effort("claude-opus-5", "none");
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    assert!(body.get("output_config").is_none());
}

#[test]
fn transform_request_reasoning_effort_and_native_structured_output_share_output_config() {
    let schema = json!({
        "type": "object",
        "properties": {"name": {"type": "string"}},
        "required": ["name"],
        "additionalProperties": false
    });
    let mut body = json!({
        "model": "claude-opus-5",
        "messages": [{"role": "user", "content": "Give me structured output"}],
        "reasoning_effort": "high",
        "response_format": {
            "type": "json_schema",
            "json_schema": {"name": "person", "strict": true, "schema": schema}
        }
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["output_config"]["effort"], "high");
    assert_eq!(body["output_config"]["format"]["schema"], schema);
}

#[test]
fn dynamic_headers_no_betas_for_generally_available_features() {
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": ""}},
                {"type": "text", "text": "Summarize this", "cache_control": {"type": "ephemeral"}}
            ]
        }],
        "thinking": {"type": "enabled", "budget_tokens": 4096},
        "tools": [{"type": "web_search_20250305", "name": "web_search"}]
    });
    let headers = provider().dynamic_headers(&body);
    assert!(headers.is_empty(), "{headers:?}");
}

#[test]
fn dynamic_headers_multiple_betas_combined() {
    let body = json!({
        "tools": [
            {"type": "computer_20250124", "display_width_px": 1024, "display_height_px": 768},
            {"type": "code_execution_20250522"}
        ]
    });
    let headers = provider().dynamic_headers(&body);
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].1, "computer-use-2025-01-24,code-execution-2025-05-22");
}

#[test]
fn dynamic_headers_no_betas_returns_empty() {
    let body = json!({
        "messages": [{"role": "user", "content": "Hi"}]
    });
    let headers = provider().dynamic_headers(&body);
    assert!(headers.is_empty());
}

#[test]
fn dynamic_headers_code_execution_beta() {
    let body = json!({
        "tools": [{"type": "code_execution_20250522"}]
    });
    let headers = provider().dynamic_headers(&body);
    assert_eq!(headers.len(), 1);
    assert!(headers[0].1.contains("code-execution-2025-05-22"));
}

#[test]
fn transform_request_tool_cache_control_propagated() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "tools": [{
            "type": "function",
            "cache_control": {"type": "ephemeral"},
            "function": {
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object", "properties": {}}
            }
        }]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let tools = body["tools"].as_array().expect("tools should be an array");
    assert_eq!(tools[0]["cache_control"]["type"], "ephemeral");
}

#[test]
fn transform_request_assistant_message_cache_control() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "user", "content": "Hi"},
            {"role": "assistant", "content": "Hello!", "cache_control": {"type": "ephemeral"}},
            {"role": "user", "content": "How are you?"}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let assistant_msg = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message should be present");
    let content = assistant_msg["content"].as_array().expect("content should be an array");
    assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
}

#[test]
fn transform_request_user_message_level_cache_control() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{
            "role": "user",
            "content": "Hello",
            "cache_control": {"type": "ephemeral"}
        }]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let content = messages[0]["content"].as_array().expect("content should be an array");
    assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
}

#[test]
fn transform_request_document_content_part() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Analyze this document"},
                {"type": "document", "document": {
                    "data": "JVBERi0xLjQ=",
                    "media_type": "application/pdf"
                }}
            ]
        }]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let content = messages[0]["content"].as_array().expect("content should be an array");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "document");
    assert_eq!(content[1]["source"]["type"], "base64");
    assert_eq!(content[1]["source"]["media_type"], "application/pdf");
    assert_eq!(content[1]["source"]["data"], "JVBERi0xLjQ=");
}

#[test]
fn transform_request_document_with_cache_control() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "document", "document": {
                    "data": "JVBERi0xLjQ=",
                    "media_type": "application/pdf"
                }, "cache_control": {"type": "ephemeral"}}
            ]
        }]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let messages = body["messages"].as_array().expect("messages should be an array");
    let content = messages[0]["content"].as_array().expect("content should be an array");
    assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
}

#[test]
fn transform_request_json_object_response_format() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Give me JSON"}],
        "response_format": {"type": "json_object"}
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert!(body.get("response_format").is_none());
    let system = body["system"].as_array().expect("system should be an array");
    assert!(
        system[0]["text"]
            .as_str()
            .expect("text should be a string")
            .contains("valid JSON")
    );
}

#[test]
fn transform_request_json_schema_response_format() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Give me structured output"}],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "person",
                "schema": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "age": {"type": "integer"}
                    }
                }
            }
        }
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert!(body.get("response_format").is_none());
    let system = body["system"].as_array().expect("system should be an array");
    let instruction = system[0]["text"].as_str().expect("text should be a string");
    assert!(instruction.contains("person"));
    assert!(instruction.contains("schema"));
}

#[test]
fn transform_request_uses_native_structured_output_for_supported_model() {
    let schema = json!({
        "type": "object",
        "properties": {"name": {"type": "string"}},
        "required": ["name"],
        "additionalProperties": false
    });
    let mut body = json!({
        "model": "claude-opus-5",
        "messages": [{"role": "user", "content": "Give me structured output"}],
        "response_format": {
            "type": "json_schema",
            "json_schema": {"name": "person", "strict": true, "schema": schema}
        }
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert_eq!(body["output_config"]["format"]["schema"], schema);
    assert!(body.get("system").is_none(), "native format needs no emulation prompt");
}

#[test]
fn transform_request_native_structured_output_closes_every_object() {
    let mut body = json!({
        "model": "claude-opus-5",
        "messages": [{"role": "user", "content": "Give me structured output"}],
        "response_format": {
            "type": "json_schema",
            "json_schema": {"name": "person", "schema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "address": {"type": "object", "properties": {"city": {"type": "string"}}},
                    "tags": {"type": "array", "items": {"type": "object", "properties": {}}},
                    "pick": {"anyOf": [{"type": "object"}, {"type": "null"}]},
                    "kept": {"type": "object", "additionalProperties": true},
                    "untyped": {"properties": {"x": {"type": "string"}}}
                },
                "$defs": {"inner": {"type": ["object", "null"], "properties": {}}}
            }}
        }
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let schema = &body["output_config"]["format"]["schema"];
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["address"]["additionalProperties"], false);
    assert_eq!(schema["properties"]["tags"]["items"]["additionalProperties"], false);
    assert_eq!(schema["properties"]["pick"]["anyOf"][0]["additionalProperties"], false);
    assert_eq!(schema["$defs"]["inner"]["additionalProperties"], false);
    assert_eq!(schema["properties"]["untyped"]["additionalProperties"], false);
    assert!(schema["properties"]["name"].get("additionalProperties").is_none());
    assert!(
        schema["properties"]["pick"]["anyOf"][1]
            .get("additionalProperties")
            .is_none()
    );
    assert_eq!(
        schema["properties"]["kept"]["additionalProperties"], true,
        "a value the caller set stays as it is"
    );
}

/// Build a request body that asks for native structured output with `schema`.
fn structured_output_body(schema: Value) -> Value {
    json!({
        "model": "claude-opus-5",
        "messages": [{"role": "user", "content": "Give me structured output"}],
        "response_format": {
            "type": "json_schema",
            "json_schema": {"name": "shape", "schema": schema}
        }
    })
}

#[test]
fn transform_request_native_structured_output_closes_every_keyword_position() {
    let mut body = structured_output_body(json!({
        "type": "object",
        "properties": {"a": {"type": "string"}},
        "oneOf": [{"type": "object"}, {"type": "null"}],
        "allOf": [{"type": "object", "properties": {"b": {"type": "string"}}}, {"properties": {}}],
        "prefixItems": [{"type": "object"}, {"type": "string"}],
        "definitions": {"legacy": {"type": "object"}},
        "patternProperties": {"^x": {"type": "object"}},
        "additionalProperties": {"type": "object", "properties": {}}
    }));
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let schema = &body["output_config"]["format"]["schema"];
    assert_eq!(schema["additionalProperties"]["additionalProperties"], false);
    assert_eq!(schema["oneOf"][0]["additionalProperties"], false);
    assert!(schema["oneOf"][1].get("additionalProperties").is_none());
    assert_eq!(schema["allOf"][0]["additionalProperties"], false);
    assert_eq!(schema["allOf"][1]["additionalProperties"], false);
    assert_eq!(schema["prefixItems"][0]["additionalProperties"], false);
    assert!(schema["prefixItems"][1].get("additionalProperties").is_none());
    assert_eq!(schema["definitions"]["legacy"]["additionalProperties"], false);
    assert_eq!(schema["patternProperties"]["^x"]["additionalProperties"], false);
}

#[test]
fn transform_request_native_structured_output_leaves_negation_and_conditionals_open() {
    let mut body = structured_output_body(json!({
        "type": "object",
        "properties": {"a": {"type": "string"}},
        "not": {"type": "object", "properties": {"a": {"const": "x"}}},
        "if": {"type": "object", "properties": {"a": {"const": "y"}}},
        "then": {"type": "object", "properties": {"b": {"type": "string"}}},
        "else": {"type": "object", "properties": {"c": {"type": "string"}}}
    }));
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let schema = &body["output_config"]["format"]["schema"];
    assert_eq!(schema["additionalProperties"], false, "the object itself is closed");
    for keyword in ["not", "if", "then", "else"] {
        assert!(
            schema[keyword].get("additionalProperties").is_none(),
            "`{keyword}` keeps its meaning, so it is not closed"
        );
    }
}

#[test]
fn transform_request_json_object_with_existing_system() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "Give me JSON"}
        ],
        "response_format": {"type": "json_object"}
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let system = body["system"].as_array().expect("system should be an array");
    assert_eq!(system.len(), 2);
    assert_eq!(system[0]["text"], "You are helpful.");
    assert!(
        system[1]["text"]
            .as_str()
            .expect("text should be a string")
            .contains("valid JSON")
    );
}

#[test]
fn transform_request_hosted_tool_passed_through() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Search the web"}],
        "tools": [
            {"type": "web_search_20250305", "name": "web_search", "max_uses": 3},
            {"type": "function", "function": {
                "name": "get_weather",
                "parameters": {"type": "object", "properties": {}}
            }}
        ]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let tools = body["tools"].as_array().expect("tools should be an array");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["type"], "web_search_20250305");
    assert_eq!(tools[0]["max_uses"], 3);
    assert_eq!(tools[1]["name"], "get_weather");
    assert!(tools[1].get("input_schema").is_some());
}

#[test]
fn transform_request_computer_use_tool_passed_through() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Use the computer"}],
        "tools": [{
            "type": "computer_20241022",
            "display_width_px": 1024,
            "display_height_px": 768
        }]
    });
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    let tools = body["tools"].as_array().expect("tools should be an array");
    assert_eq!(tools[0]["type"], "computer_20241022");
    assert_eq!(tools[0]["display_width_px"], 1024);
}

#[test]
fn transform_response_citation_blocks_skipped() {
    let mut body = json!({
        "id": "msg_cite",
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "text", "text": "According to the document, "},
            {"type": "citation", "cited_text": "Rust is fast", "document_index": 0},
            {"type": "text", "text": "Rust is a fast language."}
        ],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 50, "output_tokens": 20}
    });
    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");
    let content = body["choices"][0]["message"]["content"]
        .as_str()
        .expect("content should be a string");
    assert_eq!(content, "According to the document, Rust is a fast language.");
    assert!(!content.contains("citation"));
}

#[test]
fn is_hosted_tool_type_recognizes_all_types() {
    assert!(is_hosted_tool_type("computer_20241022"));
    assert!(is_hosted_tool_type("computer_20250124"));
    assert!(is_hosted_tool_type("web_search_20250305"));
    assert!(is_hosted_tool_type("code_execution_20250522"));
    assert!(!is_hosted_tool_type("function"));
    assert!(!is_hosted_tool_type("custom_tool"));
}

/// Anthropic's `input_schema` takes JSON Schema, so the adapter leaves it alone: `$defs`,
/// `$ref`, `const`, `oneOf`, the nullable type array and `format` all reach the wire.
#[test]
fn transform_request_keeps_json_schema_tool_parameters() {
    let schema = crate::provider::tool_schema::representative_schema();
    let model = "claude-3-5-sonnet-20241022";
    let mut body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Hi"}],
        "tools": [{
            "type": "function",
            "function": {"name": "lookup", "strict": true, "parameters": schema}
        }]
    });

    crate::provider::tool_schema::adapt_for_provider(&provider(), &mut body, model)
        .expect("Anthropic takes JSON Schema");
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["tools"][0]["input_schema"], schema);
}
