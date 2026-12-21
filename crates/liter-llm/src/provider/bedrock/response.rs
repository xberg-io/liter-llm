//! Bedrock Converse response -> OpenAI chat completion translation.

use serde_json::{Value, json};

use super::cache::cache_token_counts;
use super::converse_finish_reason;
use crate::error::Result;

/// Normalize a Bedrock Converse API response to OpenAI chat completion format.
///
/// See [`super::BedrockProvider`]'s `transform_response` for the known
/// limitation on the `model` field.
pub(super) fn transform_converse_response(body: &mut Value) -> Result<()> {
    let stop_reason = body.get("stopReason").and_then(|s| s.as_str()).unwrap_or("end_turn");
    let usage = body.get("usage").cloned();

    let content_blocks = body
        .pointer("/output/message/content")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();

    let text: String = content_blocks
        .iter()
        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("");

    let tool_calls = tool_calls_from_blocks(&content_blocks);

    let finish_reason = converse_finish_reason(stop_reason);

    let usage = openai_usage(usage.as_ref());

    let response_id = body
        .get("requestId")
        .or_else(|| body.get("conversationId"))
        .cloned()
        .unwrap_or_else(|| json!("bedrock-resp"));

    let content_value: serde_json::Value = if text.is_empty() { json!(null) } else { json!(text) };

    let mut message = json!({"role": "assistant", "content": content_value});
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }

    let thinking = thinking_blocks(&content_blocks);
    // ~keep `redacted_thinking` blocks carry no text, so they only appear in `thinking_blocks`.
    let reasoning_content: String = thinking.iter().filter_map(|b| b["thinking"].as_str()).collect();
    if !reasoning_content.is_empty() {
        message["reasoning_content"] = json!(reasoning_content);
    }
    if !thinking.is_empty() {
        message["thinking_blocks"] = json!(thinking);
    }

    *body = json!({
        "id": response_id,
        "object": "chat.completion",
        "created": crate::provider::unix_timestamp_secs(),
        "model": "",
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason
        }],
        "usage": usage
    });

    Ok(())
}

/// OpenAI `usage` object for a Converse `usage` block.
fn openai_usage(usage: Option<&Value>) -> Value {
    let input_tokens = usage
        .and_then(|u| u.get("inputTokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .and_then(|u| u.get("outputTokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    // ~keep Converse's `inputTokens` excludes cached tokens, so the prompt count is the
    // ~keep three fields together, matching what the Anthropic provider reports.
    let (cached_tokens, cache_creation_tokens) = cache_token_counts(usage);
    let prompt_tokens = input_tokens + cached_tokens + cache_creation_tokens;

    json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": output_tokens,
        "total_tokens": prompt_tokens + output_tokens,
        "prompt_tokens_details": {
            "cached_tokens": cached_tokens,
            "cache_creation_tokens": cache_creation_tokens,
            "audio_tokens": 0
        }
    })
}

/// OpenAI `tool_calls` entries for every `toolUse` content block.
fn tool_calls_from_blocks(content_blocks: &[Value]) -> Vec<Value> {
    content_blocks
        .iter()
        .filter_map(|b| {
            b.get("toolUse").map(|tu| {
                let arguments = serde_json::to_string(tu.get("input").unwrap_or(&json!({}))).unwrap_or_default();
                json!({
                    "id": tu.get("toolUseId"),
                    "type": "function",
                    "function": {
                        "name": tu.get("name"),
                        "arguments": arguments
                    }
                })
            })
        })
        .collect()
}

fn thinking_blocks(blocks: &[Value]) -> Vec<Value> {
    let mut text_offset = 0;
    let mut tool_call_offset = 0;
    let mut thinking = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if let Some(text) = block.get("text").and_then(Value::as_str) {
            text_offset += text.len();
        }
        if block.get("toolUse").is_some() {
            tool_call_offset += 1;
        }
        let mut result = if let Some(reasoning) = block.pointer("/reasoningContent/reasoningText") {
            json!({"type": "thinking", "thinking": reasoning["text"], "signature": reasoning["signature"]})
        } else if let Some(data) = block.pointer("/reasoningContent/redactedContent") {
            json!({"type": "redacted_thinking", "data": data})
        } else {
            continue;
        };
        result["index"] = json!(index);
        result["text_offset"] = json!(text_offset);
        result["tool_call_offset"] = json!(tool_call_offset);
        thinking.push(result);
    }
    thinking
}
