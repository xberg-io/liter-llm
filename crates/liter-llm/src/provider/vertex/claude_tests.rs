//! Claude models on Vertex AI reuse the Anthropic request, response and stream transforms.

use serde_json::json;

use super::tests::provider;
use crate::provider::Provider;

#[test]
fn claude_transform_response_keeps_usage_tool_calls_and_thinking() {
    let mut body = json!({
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

    provider()
        .transform_response(&mut body)
        .expect("Claude response transform");

    let choice = &body["choices"][0];
    let message = &choice["message"];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert_eq!(message["content"], "Checking.");
    assert_eq!(message["reasoning_content"], "Need the weather.");
    assert_eq!(message["thinking_blocks"][0]["signature"], "sig-vertex");
    assert_eq!(message["tool_calls"][0]["function"]["name"], "get_weather");
    let arguments: serde_json::Value = serde_json::from_str(
        message["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .expect("arguments"),
    )
    .expect("arguments are JSON");
    assert_eq!(arguments, json!({"city": "Paris"}));

    let usage = &body["usage"];
    assert_eq!(usage["prompt_tokens"], 310);
    assert_eq!(usage["completion_tokens"], 7);
    assert_eq!(usage["total_tokens"], 317);
    assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 200);
    assert_eq!(usage["prompt_tokens_details"]["cache_creation_tokens"], 100);
}

#[test]
fn claude_stream_events_parse_tool_calls_thinking_and_split_usage() {
    let p = provider();

    let start = p
        .parse_stream_event(
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":200,"output_tokens":0}}}"#,
        )
        .expect("message_start")
        .expect("a chunk");
    assert_eq!(start.choices[0].delta.role.as_deref(), Some("assistant"));
    assert_eq!(start.usage.as_ref().map(|usage| usage.prompt_tokens), Some(310));

    let thinking = p
        .parse_stream_event(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        )
        .expect("thinking start")
        .expect("a chunk");
    assert_eq!(
        thinking.choices[0]
            .delta
            .thinking_blocks
            .as_ref()
            .map(|blocks| blocks[0].block_type.as_deref()),
        Some(Some("thinking"))
    );
    let thinking_delta = p
        .parse_stream_event(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Need it."}}"#,
        )
        .expect("thinking delta")
        .expect("a chunk");
    assert_eq!(
        thinking_delta.choices[0]
            .delta
            .thinking_blocks
            .as_ref()
            .map(|blocks| blocks[0].thinking.as_deref()),
        Some(Some("Need it."))
    );

    let tool = p
        .parse_stream_event(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01","name":"get_weather"}}"#,
        )
        .expect("tool start")
        .expect("a chunk");
    let tool_call = &tool.choices[0].delta.tool_calls.as_ref().expect("tool call")[0];
    assert_eq!(
        tool_call
            .function
            .as_ref()
            .and_then(|function| function.name.as_deref()),
        Some("get_weather")
    );
    let arguments = p
        .parse_stream_event(
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"city\":\"Paris\"}"}}"#,
        )
        .expect("tool arguments")
        .expect("a chunk");
    assert_eq!(
        arguments.choices[0].delta.tool_calls.as_ref().expect("tool call")[0]
            .function
            .as_ref()
            .and_then(|function| function.arguments.as_deref()),
        Some("{\"city\":\"Paris\"}")
    );

    let end = p
        .parse_stream_event(
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
        )
        .expect("message_delta")
        .expect("a chunk");
    assert_eq!(
        end.choices[0].finish_reason,
        Some(crate::types::FinishReason::ToolCalls)
    );
    assert_eq!(end.usage.as_ref().map(|usage| usage.completion_tokens), Some(7));
}
