//! Anthropic Messages API response -> OpenAI chat completion translation.

use serde_json::{Value, json};

use super::map_stop_reason;
use crate::error::Result;
use crate::types::raw_json::encode;
use crate::types::{CitationEntry, ThinkingBlock};

/// Normalize an Anthropic Messages API response into OpenAI chat completion
/// format. A body without `stop_reason` is assumed to already be OpenAI-shaped
/// and is left untouched.
pub(super) fn transform_response(body: &mut Value) -> Result<()> {
    if body.get("stop_reason").is_none() {
        return Ok(());
    }

    let id = body.get("id").cloned().unwrap_or(json!(""));
    let model = body.get("model").cloned().unwrap_or(json!(""));

    let content_blocks = body.get("content").and_then(|v| v.as_array()).cloned();

    // ~keep Exclude Anthropic thinking blocks from user-facing content; they are surfaced
    // ~keep separately via `reasoning_content` below.
    // ~keep CitationEntry text is already present in adjacent text blocks.
    let text_content: Option<String> = content_blocks
        .as_ref()
        .map(|blocks| joined_block_text(blocks, "text", "text"));

    // ~keep Fold `thinking` blocks' text into `reasoning_content`, mirroring the
    // ~keep OpenAI-compatible `reasoning_content` extension (DeepSeek R1, Qwen).
    // ~keep `redacted_thinking` blocks carry no visible text and are skipped.
    let reasoning_content: Option<String> = content_blocks.as_ref().and_then(|blocks| {
        let joined = joined_block_text(blocks, "thinking", "thinking");
        if joined.is_empty() { None } else { Some(joined) }
    });

    let tool_calls: Option<Vec<Value>> = content_blocks.as_ref().map(|blocks| tool_calls_from_blocks(blocks));

    let citations = content_blocks.as_deref().map(citations_from_blocks).unwrap_or_default();

    let stop_reason = body.get("stop_reason").and_then(|v| v.as_str()).unwrap_or("end_turn");
    let finish_reason = map_stop_reason(stop_reason);

    let usage = usage_token_counts(body);

    let mut message = assistant_message(text_content.as_deref(), tool_calls, reasoning_content);

    if !citations.is_empty() {
        message["citations"] = json!(citations);
    }

    attach_replay_blocks(&mut message, content_blocks.as_deref());

    *body = json!({
        "id": id,
        "object": "chat.completion",
        "created": crate::provider::unix_timestamp_secs(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason
        }],
        "usage": {
            "prompt_tokens": usage.prompt_tokens,
            "completion_tokens": usage.output_tokens,
            "total_tokens": usage.prompt_tokens + usage.output_tokens,
            "prompt_tokens_details": {
                "cached_tokens": usage.cache_read_tokens,
                "cache_creation_tokens": usage.cache_creation_tokens,
                "audio_tokens": 0
            }
        }
    });

    Ok(())
}

/// Attach the content blocks a later request has to send back to Anthropic.
fn attach_replay_blocks(message: &mut Value, content_blocks: Option<&[Value]>) {
    // ~keep Anthropic requires thinking blocks back unchanged, signature included, at their
    // ~keep position in the turn; `reasoning_content` above cannot carry either.
    let thinking_blocks = content_blocks.map(thinking_blocks).unwrap_or_default();
    if !thinking_blocks.is_empty() {
        message["thinking_blocks"] = json!(thinking_blocks);
    }

    // ~keep Hosted tools run on Anthropic's side, so their blocks must go back verbatim: a
    // ~keep rebuilt `tool_use` for them would have no matching result (#535).
    let server_tool_blocks = content_blocks.map(server_tool_blocks).unwrap_or_default();
    if !server_tool_blocks.is_empty() {
        message["server_tool_blocks"] = json!(server_tool_blocks);
    }
}

/// The thinking blocks of a turn, each with its position: its block index, and the text
/// (in bytes of the joined `content`) and tool calls that come before it.
fn thinking_blocks(blocks: &[Value]) -> Vec<ThinkingBlock> {
    let mut text_offset = 0usize;
    let mut tool_call_offset = 0usize;
    let mut thinking_blocks = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => text_offset += block.get("text").and_then(Value::as_str).map_or(0, str::len),
            Some("tool_use") => tool_call_offset += 1,
            Some("thinking" | "redacted_thinking") => thinking_blocks.push(ThinkingBlock {
                text_offset: u32::try_from(text_offset).ok(),
                tool_call_offset: u32::try_from(tool_call_offset).ok(),
                ..super::thinking_block(block, u32::try_from(index).ok())
            }),
            _ => {}
        }
    }
    thinking_blocks
}

/// The blocks a hosted tool produced, each with its position in the turn, as the response
/// message carries them: the block object itself, not its compact text.
fn server_tool_blocks(blocks: &[Value]) -> Vec<Value> {
    let mut text_offset = 0usize;
    let mut tool_call_offset = 0usize;
    let mut server_tool_blocks = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if super::is_server_tool_block(block) {
            server_tool_blocks.push(json!({
                "block": block,
                "index": index,
                "text_offset": text_offset,
                "tool_call_offset": tool_call_offset
            }));
            continue;
        }
        match block.get("type").and_then(Value::as_str) {
            Some("text") => text_offset += block.get("text").and_then(Value::as_str).map_or(0, str::len),
            Some("tool_use") => tool_call_offset += 1,
            _ => {}
        }
    }
    server_tool_blocks
}

/// The citations of a turn: the `citations` of its text blocks, and the standalone
/// `citation` blocks of the older shape, in order, each with the end of the text block it
/// belongs to.
fn citations_from_blocks(blocks: &[Value]) -> Vec<CitationEntry> {
    let mut text_offset = 0usize;
    let mut citations = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("citation") => citations.push(CitationEntry {
                citation: Some(encode(block)),
                text_offset: u32::try_from(text_offset).ok(),
            }),
            Some("text") => {
                text_offset += block.get("text").and_then(Value::as_str).map_or(0, str::len);
                citations.extend(
                    block
                        .get("citations")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .map(|citation| CitationEntry {
                            citation: Some(encode(citation)),
                            text_offset: u32::try_from(text_offset).ok(),
                        }),
                );
            }
            _ => {}
        }
    }
    citations
}

/// Concatenate, in order, the `field` text of every block whose `type` is
/// `block_type`.
fn joined_block_text(blocks: &[Value], block_type: &str, field: &str) -> String {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some(block_type))
        .filter_map(|b| b.get(field).and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("")
}

/// OpenAI `tool_calls` entries for every client `tool_use` block. A hosted tool's
/// `server_tool_use` block is not a client call: it goes back verbatim (#535).
fn tool_calls_from_blocks(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
        .map(|b| {
            let arguments = serde_json::to_string(b.get("input").unwrap_or(&json!({}))).unwrap_or_default();
            json!({
                "id": b.get("id").cloned().unwrap_or(json!("")),
                "type": "function",
                "function": {
                    "name": b.get("name").cloned().unwrap_or(json!("")),
                    "arguments": arguments
                }
            })
        })
        .collect()
}

/// `(prompt_tokens, completion_tokens)` from Anthropic `usage`. Prompt tokens
/// include cache-creation and cache-read input tokens.
struct AnthropicUsage {
    prompt_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
}

fn usage_token_counts(body: &Value) -> AnthropicUsage {
    let input_tokens = body
        .pointer("/usage/input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_creation_tokens = body
        .pointer("/usage/cache_creation_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_read_tokens = body
        .pointer("/usage/cache_read_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = body
        .pointer("/usage/output_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let prompt_tokens = input_tokens + cache_creation_tokens + cache_read_tokens;
    AnthropicUsage {
        prompt_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
    }
}

/// Build the OpenAI `assistant` message from the extracted parts.
fn assistant_message(
    text_content: Option<&str>,
    tool_calls: Option<Vec<Value>>,
    reasoning_content: Option<String>,
) -> Value {
    let has_tool_calls = tool_calls.as_ref().is_some_and(|tc| !tc.is_empty());
    // ~keep Absent visible text maps to null (OpenAI convention), whether the turn
    // ~keep carried only tool calls, only reasoning/thinking, or nothing at all.
    let message_content = match text_content {
        Some(text) if !text.is_empty() => json!(text),
        _ => Value::Null,
    };

    let mut message = json!({
        "role": "assistant",
        "content": message_content
    });

    if let (Some(tc), true) = (tool_calls, has_tool_calls) {
        message["tool_calls"] = json!(tc);
    }

    if let Some(reasoning) = reasoning_content {
        message["reasoning_content"] = json!(reasoning);
    }

    message
}
