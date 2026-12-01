//! Hosted tool blocks survive a round trip: a response keeps Anthropic's `server_tool_use`
//! and `*_tool_result` blocks out of `tool_calls`, in `server_tool_blocks`, and the next
//! request sends them back unchanged (#535).

use serde_json::{Value, json};

use super::*;
use crate::provider::ToolCallNumbering;
use crate::types::{AssistantMessage, ChatCompletionChunk, ChatStreamAccumulator, ServerToolBlock};

use super::tests::provider;

fn hosted_tool_turn() -> Value {
    json!([
        {
            "type": "text",
            "text": "Let me search.",
            "citations": [{
                "type": "web_search_result_location",
                "url": "https://example.com",
                "title": "Example",
                "encrypted_index": "Eo8BCioIAhgBIiQyYjQ0OWJmZi1lNm",
                "cited_text": "search"
            }]
        },
        {
            "type": "server_tool_use",
            "id": "srvtoolu_01",
            "name": "web_search",
            "input": {"query": "rust"}
        },
        {
            "type": "web_search_tool_result",
            "tool_use_id": "srvtoolu_01",
            "content": [{"type": "web_search_result", "title": "Rust", "url": "https://rust-lang.org"}]
        },
        {"type": "text", "text": "Done."},
        {"type": "tool_use", "id": "toolu_02", "name": "get_weather", "input": {"city": "Paris"}}
    ])
}

fn transformed_response(content: Value) -> Value {
    let mut body = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": content,
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 10, "output_tokens": 20}
    });
    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");
    body["choices"][0]["message"].clone()
}

fn request_body(assistant: Value) -> Value {
    json!({
        "model": "claude-haiku-5-5",
        "messages": [
            {"role": "user", "content": "What is new in Rust?"},
            assistant,
            {"role": "tool", "tool_call_id": "toolu_02", "content": "18C"}
        ]
    })
}

fn transformed_request(assistant: Value) -> Value {
    let mut body = request_body(assistant);
    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");
    body["messages"][1].clone()
}

/// The assistant turn the next request sends after a reply without streaming.
fn replayed(message: &Value) -> Value {
    let typed: AssistantMessage = serde_json::from_value(message.clone()).expect("assistant message");
    let mut assistant = serde_json::to_value(typed).expect("serialize");
    assistant["role"] = json!("assistant");
    transformed_request(assistant)
}

#[test]
fn response_keeps_hosted_tool_blocks_out_of_tool_calls() {
    let message = transformed_response(hosted_tool_turn());
    let tool_calls = message["tool_calls"].as_array().expect("tool_calls should be an array");
    assert_eq!(
        tool_calls.len(),
        1,
        "only the client tool is a tool call, got: {message}"
    );
    assert_eq!(tool_calls[0]["id"], "toolu_02");
}

#[test]
fn response_keeps_hosted_tool_blocks_verbatim_with_position() {
    let message = transformed_response(hosted_tool_turn());
    let blocks = message["server_tool_blocks"]
        .as_array()
        .expect("server_tool_blocks should be an array");
    assert_eq!(blocks.len(), 2, "got: {message}");
    assert_eq!(blocks[0]["block"], hosted_tool_turn()[1]);
    assert_eq!(blocks[0]["index"], 1);
    assert_eq!(blocks[0]["text_offset"], 14);
    assert_eq!(blocks[0]["tool_call_offset"], 0);
    assert_eq!(blocks[1]["block"], hosted_tool_turn()[2]);
    assert_eq!(blocks[1]["index"], 2);
}

#[test]
fn response_surfaces_citations_with_their_text_block_offset() {
    let message = transformed_response(hosted_tool_turn());
    let citations = message["citations"].as_array().expect("citations should be an array");
    assert_eq!(citations.len(), 1);
    assert_eq!(citations[0]["text_offset"], 14);
    let citation: Value =
        serde_json::from_str(citations[0]["citation"].as_str().expect("citation text")).expect("citation is JSON");
    assert_eq!(
        citation,
        json!({
            "type": "web_search_result_location",
            "url": "https://example.com",
            "title": "Example",
            "encrypted_index": "Eo8BCioIAhgBIiQyYjQ0OWJmZi1lNm",
            "cited_text": "search"
        })
    );
}

#[test]
fn compact_json_fields_keep_their_wire_shape() {
    let message = transformed_response(hosted_tool_turn());
    let typed: AssistantMessage = serde_json::from_value(message.clone()).expect("assistant message");
    let citations = typed.citations.as_deref().expect("citations");
    assert_eq!(citations.len(), 1);
    let citation = citations[0].citation.as_deref().expect("citation text");
    assert!(citation.starts_with('{'), "got: {citation}");
    assert_eq!(citations[0].text_offset, Some(14));

    // ~keep The typed message carries the text, which is what every binding decodes.
    let mut assistant = serde_json::to_value(&typed).expect("serialize");
    assert!(assistant["citations"][0]["citation"].is_string(), "got: {assistant}");
    assert!(
        assistant["server_tool_blocks"][0]["block"].is_string(),
        "got: {assistant}"
    );

    // ~keep The request rebuilds the content block object from that text.
    assistant["role"] = json!("assistant");
    let request = transformed_request(assistant);
    assert_eq!(request["content"][1], hosted_tool_turn()[1], "got: {request}");
    assert_eq!(request["content"][2], hosted_tool_turn()[2], "got: {request}");

    let round_trip: AssistantMessage =
        serde_json::from_value(serde_json::to_value(&typed).expect("serialize")).expect("round trip");
    assert_eq!(round_trip, typed);
}

#[test]
fn a_replayed_hosted_tool_turn_sends_its_citations_and_blocks_back_unchanged() {
    let message = transformed_response(hosted_tool_turn());
    let replayed = replayed(&message);
    assert_eq!(replayed["content"], hosted_tool_turn(), "got: {replayed}");
    // ~keep Anthropic needs a web search citation's `encrypted_index` back on its text block.
    assert_eq!(
        replayed["content"][0]["citations"][0]["encrypted_index"],
        "Eo8BCioIAhgBIiQyYjQ0OWJmZi1lNm"
    );
}

#[test]
fn a_request_with_compact_text_blocks_replays_as_objects() {
    // ~keep A typed binding sends `block` as compact JSON text; the core request must still
    // ~keep replay the content block object Anthropic requires.
    let request = json!({
        "model": "claude-haiku-5-5",
        "messages": [
            {"role": "user", "content": "What is new in Rust?"},
            {"role": "assistant", "content": "Hi", "server_tool_blocks": [{
                "block": "{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_01\",\"name\":\"web_search\",\"input\":{\"query\":\"rust\"}}",
                "index": 0
            }]}
        ]
    });
    let typed: crate::types::ChatCompletionRequest = serde_json::from_value(request).expect("request decodes");
    let mut body = serde_json::to_value(&typed).expect("request serializes");
    provider().transform_request(&mut body).expect("request transforms");

    let content = body["messages"][1]["content"].as_array().expect("content blocks");
    assert!(
        content
            .iter()
            .any(|block| block["type"] == "server_tool_use" && block["input"]["query"] == "rust"),
        "got: {body}"
    );
}

#[test]
fn a_turn_with_only_hosted_tool_blocks_has_no_tool_calls() {
    let turn = json!([
        {"type": "server_tool_use", "id": "srvtoolu_01", "name": "web_search", "input": {"query": "rust"}},
        {
            "type": "web_search_tool_result",
            "tool_use_id": "srvtoolu_01",
            "content": [{"type": "web_search_result", "title": "Rust", "url": "https://rust-lang.org"}]
        }
    ]);
    let message = transformed_response(turn.clone());
    assert!(message.get("tool_calls").is_none(), "got: {message}");
    assert_eq!(
        replayed(&message),
        json!({"role": "assistant", "content": turn}),
        "the turn goes back as Anthropic sent it, which is what `pause_turn` needs"
    );
}

#[test]
fn a_hosted_tool_block_without_block_object_is_a_bad_request() {
    let mut body = request_body(json!({
        "role": "assistant",
        "content": "Hi",
        "server_tool_blocks": [{"index": 0}]
    }));
    match provider().transform_request(&mut body) {
        Err(crate::error::LiterLlmError::BadRequest { message, .. }) => {
            assert!(message.contains("server_tool_blocks[0].block"), "{message}");
        }
        other => panic!("expected a bad request, got {other:?}"),
    }
}

fn stream_events() -> &'static [&'static str] {
    &[
        r#"{"type":"message_start","message":{"id":"msg_1","model":"claude-haiku-5-5","usage":{"input_tokens":10}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Let me search."}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://example.com","title":"Example","encrypted_index":"Eo8BCioIAhgBIiQyYjQ0OWJmZi1lNm","cited_text":"search"}}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_01","name":"web_search","input":{}}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":"}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"rust\"}"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_01","content":[{"type":"web_search_result","title":"Rust","url":"https://rust-lang.org"}]}}"#,
        r#"{"type":"content_block_stop","index":2}"#,
        r#"{"type":"content_block_start","index":3,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"Done."}}"#,
        r#"{"type":"content_block_stop","index":3}"#,
        r#"{"type":"content_block_start","index":4,"content_block":{"type":"tool_use","id":"toolu_02","name":"get_weather","input":{}}}"#,
        r#"{"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":"{\"city\":\"Paris\"}"}}"#,
        r#"{"type":"content_block_stop","index":4}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}"#,
    ]
}

/// The chunks the client produces for [`stream_events`]: the provider event, then the
/// per-stream tool call numbering.
fn client_chunks() -> Vec<ChatCompletionChunk> {
    let mut numbering = ToolCallNumbering::default();
    let mut chunks = Vec::new();
    for event in stream_events() {
        let Some(mut chunk) = provider().parse_stream_event(event).expect("parse_stream_event") else {
            continue;
        };
        numbering.renumber(&mut chunk);
        chunks.push(chunk);
    }
    chunks
}

/// The content block a [`ServerToolBlock`] carries, parsed from its compact JSON text.
fn block_value(block: &ServerToolBlock) -> Value {
    serde_json::from_str(block.block.as_deref().expect("block")).expect("block is JSON")
}

#[test]
fn direct_parser_output_accumulates_without_the_client_renumbering() {
    let mut accumulator = ChatStreamAccumulator::new();
    for event in stream_events() {
        if let Some(chunk) = provider().parse_stream_event(event).expect("parse_stream_event") {
            accumulator.push(&chunk);
        }
    }
    let response = accumulator.finish().expect("streamed response");
    let message = &response.choices[0].message;
    let calls = message.tool_calls.as_deref().unwrap_or_default();
    assert_eq!(calls.len(), 1, "only the client tool is a call, got: {message:?}");
    assert_eq!(calls[0].function.name, "get_weather");
    let blocks = message.server_tool_blocks.as_deref().expect("hosted blocks");
    assert_eq!(blocks.len(), 2, "got: {message:?}");
    assert_eq!(block_value(&blocks[0])["input"]["query"], "rust");
}

#[test]
fn stream_emits_hosted_tool_blocks_instead_of_tool_calls() {
    let chunks = client_chunks();
    let server_blocks: Vec<ServerToolBlock> = chunks
        .iter()
        .flat_map(|chunk| chunk.choices[0].delta.server_tool_blocks.iter().flatten().cloned())
        .collect();
    assert_eq!(server_blocks.len(), 4, "two blocks and two input fragments");
    assert_eq!(server_blocks[0].index, Some(1));
    assert_eq!(block_value(&server_blocks[0])["type"], "server_tool_use");
    assert_eq!(server_blocks[1].index, Some(1));
    assert_eq!(server_blocks[3].index, Some(2));
    assert_eq!(block_value(&server_blocks[3])["type"], "web_search_tool_result");

    let call_names: Vec<&str> = chunks
        .iter()
        .flat_map(|chunk| chunk.choices[0].delta.tool_calls.iter().flatten())
        .filter_map(|call| call.function.as_ref().and_then(|function| function.name.as_deref()))
        .collect();
    assert_eq!(call_names, ["get_weather"], "only the client tool starts a call");
}

#[test]
fn stream_and_full_reply_agree_on_hosted_tool_blocks() {
    let mut accumulator = ChatStreamAccumulator::new();
    for chunk in client_chunks() {
        accumulator.push(&chunk);
    }
    let streamed = accumulator.finish().expect("streamed response").choices[0]
        .message
        .clone();
    let full: AssistantMessage =
        serde_json::from_value(transformed_response(hosted_tool_turn())).expect("assistant message");
    assert_eq!(streamed, full);
}

#[test]
fn stream_hosted_tool_use_input_is_moved_off_the_tool_calls() {
    let chunks = client_chunks();
    let partial_json: String = chunks
        .iter()
        .flat_map(|chunk| chunk.choices[0].delta.server_tool_blocks.iter().flatten())
        .filter_map(|fragment| fragment.partial_json.clone())
        .collect();
    assert_eq!(partial_json, "{\"query\":\"rust\"}");
    let call_indexes: Vec<u32> = chunks
        .iter()
        .flat_map(|chunk| chunk.choices[0].delta.tool_calls.iter().flatten())
        .map(|call| call.index)
        .collect();
    assert_eq!(call_indexes, [0, 0], "only the client call is numbered");
}
