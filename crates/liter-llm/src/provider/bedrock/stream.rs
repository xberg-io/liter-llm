//! Bedrock ConverseStream event -> OpenAI `ChatCompletionChunk` translation.

use serde_json::{Value, json};

use super::cache::cache_token_counts;
use super::converse_finish_reason;
use crate::error::{LiterLlmError, Result};
use crate::types::{ChatCompletionChunk, ThinkingBlock};

/// Parse a Bedrock ConverseStream EventStream event into a `ChatCompletionChunk`.
///
/// Bedrock ConverseStream events:
/// - `messageStart` → role delta
/// - `contentBlockStart` → tool_use start (with toolUseId and name)
/// - `contentBlockDelta` → text, tool arguments, or reasoning fragments
/// - `contentBlockStop` → (ignored)
/// - `messageStop` → finish_reason
/// - `metadata` → usage (emitted as a final chunk with empty delta)
///
/// Returns `Ok(None)` for events that don't map to a chunk (e.g. `contentBlockStop`).
///
/// **Known limitation:** The `id` field is hardcoded to `"bedrock-stream"` and
/// `model` is always `""` on every chunk.  Bedrock's ConverseStream protocol does
/// not include a request/response ID or model name in its event payloads, and
/// this parser is stateless so it cannot carry forward values from the original
/// request.  This differs from the OpenAI format where every chunk includes the
/// real `id` and `model`.
pub(crate) fn parse_bedrock_stream_event(event_type: &str, payload: &str) -> Result<Option<ChatCompletionChunk>> {
    let v: Value = serde_json::from_str(payload).map_err(|e| LiterLlmError::Streaming {
        message: format!("Bedrock stream event parse error: {e}"),
    })?;

    match event_type {
        "messageStart" => message_start_chunk(&v),
        "contentBlockStart" => content_block_start_chunk(&v),
        "contentBlockDelta" => content_block_delta_chunk(&v),
        "contentBlockStop" => Ok(None),
        "messageStop" => message_stop_chunk(&v),
        "metadata" => metadata_chunk(&v),
        _ => Ok(None),
    }
}

/// The error for an EventStream `exception` frame: the error kind that the same
/// body gives in an HTTP reply. An exception type that has no HTTP equivalent
/// stays a generic streaming error.
pub(crate) fn exception_error(exception_type: &str, payload: &str) -> LiterLlmError {
    let provider_message = serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| payload.to_owned());
    let message = format!("Bedrock EventStream exception ({exception_type}): {provider_message}");
    let status = match exception_type {
        "validationException" => 400,
        "accessDeniedException" => 403,
        "resourceNotFoundException" => 404,
        "modelTimeoutException" => 408,
        "throttlingException" | "modelNotReadyException" => 429,
        "modelStreamErrorException" | "modelErrorException" => 424,
        "internalServerException" => 500,
        "serviceUnavailableException" => 503,
        _ => return LiterLlmError::Streaming { message },
    };
    crate::provider::stream_error_event(&json!({ "error": { "message": message } }), Some(status), false)
        .unwrap_or(LiterLlmError::Streaming { message })
}

/// Deserialize a chunk built as JSON, mapping failures to a streaming error.
fn chunk_from_json(chunk_json: Value) -> Result<ChatCompletionChunk> {
    serde_json::from_value(chunk_json).map_err(|e| LiterLlmError::Streaming {
        message: format!("Bedrock chunk deserialization error: {e}"),
    })
}

/// `messageStart`: a role-only delta.
fn message_start_chunk(v: &Value) -> Result<Option<ChatCompletionChunk>> {
    let role = v.get("role").and_then(|r| r.as_str()).unwrap_or("assistant");
    chunk_from_json(json!({
        "id": "bedrock-stream",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "",
        "choices": [{
            "index": 0,
            "delta": {"role": role},
            "finish_reason": null
        }]
    }))
    .map(Some)
}

/// `contentBlockStart`: a tool-call header for `toolUse` blocks; nothing otherwise.
fn content_block_start_chunk(v: &Value) -> Result<Option<ChatCompletionChunk>> {
    let index = v.get("contentBlockIndex").and_then(|i| i.as_u64()).unwrap_or(0);
    if let Some(tool_use) = v.pointer("/start/toolUse") {
        let tool_use_id = tool_use.get("toolUseId").and_then(|t| t.as_str()).unwrap_or("");
        let name = tool_use.get("name").and_then(|n| n.as_str()).unwrap_or("");
        chunk_from_json(json!({
            "id": "bedrock-stream",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": index,
                        "id": tool_use_id,
                        "type": "function",
                        "function": {"name": name, "arguments": ""}
                    }]
                },
                "finish_reason": null
            }]
        }))
        .map(Some)
    } else {
        Ok(None)
    }
}

/// `contentBlockDelta`: a text, tool-argument, or reasoning delta; unknown shapes
/// are logged and skipped.
fn content_block_delta_chunk(v: &Value) -> Result<Option<ChatCompletionChunk>> {
    let index = v.get("contentBlockIndex").and_then(|i| i.as_u64()).unwrap_or(0);

    if let Some(text) = v.pointer("/delta/text").and_then(|t| t.as_str()) {
        return chunk_from_json(json!({
            "id": "bedrock-stream",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "",
            "choices": [{
                "index": 0,
                "delta": {"content": text},
                "finish_reason": null
            }]
        }))
        .map(Some);
    }

    if let Some(input_json) = v.pointer("/delta/toolUse/input").and_then(|i| i.as_str()) {
        return chunk_from_json(json!({
            "id": "bedrock-stream",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": index,
                        "function": {"arguments": input_json}
                    }]
                },
                "finish_reason": null
            }]
        }))
        .map(Some);
    }

    if let Some(reasoning) = v.pointer("/delta/reasoningContent") {
        return reasoning_delta_chunk(reasoning, index);
    }

    tracing::warn!(
        content_block_index = index,
        "Bedrock contentBlockDelta with unrecognized delta shape; skipping"
    );

    Ok(None)
}

fn reasoning_delta_chunk(reasoning: &Value, index: u64) -> Result<Option<ChatCompletionChunk>> {
    let field = |name| reasoning.get(name).and_then(Value::as_str).map(str::to_owned);
    let fragment = ThinkingBlock {
        index: u32::try_from(index).ok(),
        thinking: field("text"),
        signature: field("signature"),
        data: field("redactedContent"),
        ..Default::default()
    };
    if fragment.thinking.is_none() && fragment.signature.is_none() && fragment.data.is_none() {
        return Ok(None);
    }
    chunk_from_json(json!({
        "id": "bedrock-stream",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "",
        "choices": [{
            "index": 0,
            "delta": {
                "reasoning_content": fragment.thinking,
                "thinking_blocks": [fragment],
            },
            "finish_reason": null
        }]
    }))
    .map(Some)
}

/// `messageStop`: an empty delta carrying the mapped `finish_reason`.
fn message_stop_chunk(v: &Value) -> Result<Option<ChatCompletionChunk>> {
    // ~keep The Converse API always sends `stopReason`; defaulting a missing one
    // would turn a malformed final event into a normal completion (#295).
    let stop_reason = v
        .get("stopReason")
        .and_then(|s| s.as_str())
        .ok_or_else(|| LiterLlmError::Streaming {
            message: "Bedrock messageStop event is missing stopReason".into(),
        })?;
    let finish_reason = converse_finish_reason(stop_reason);
    chunk_from_json(json!({
        "id": "bedrock-stream",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason
        }]
    }))
    .map(Some)
}

/// `metadata`: a choice-less chunk carrying usage.
fn metadata_chunk(v: &Value) -> Result<Option<ChatCompletionChunk>> {
    let input_tokens = v.pointer("/usage/inputTokens").and_then(|t| t.as_u64()).unwrap_or(0);
    let output_tokens = v.pointer("/usage/outputTokens").and_then(|t| t.as_u64()).unwrap_or(0);
    // ~keep Converse's `inputTokens` excludes cached tokens, so the prompt count is the
    // ~keep three fields together, matching what the Anthropic provider reports.
    let (cached_tokens, cache_creation_tokens) = cache_token_counts(v.get("usage"));
    let prompt_tokens = input_tokens + cached_tokens + cache_creation_tokens;
    chunk_from_json(json!({
        "id": "bedrock-stream",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "",
        "choices": [],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": output_tokens,
            "total_tokens": prompt_tokens + output_tokens,
            "prompt_tokens_details": {
                "cached_tokens": cached_tokens,
                "cache_creation_tokens": cache_creation_tokens,
                "audio_tokens": 0
            }
        }
    }))
    .map(Some)
}

#[cfg(test)]
#[test]
fn converse_stream_accumulates_reasoning_and_signatures() {
    let mut accumulator = crate::types::ThinkingBlockAccumulator::new();
    for payload in [
        json!({"contentBlockIndex": 0, "delta": {"text": "Before"}}),
        json!({"contentBlockIndex": 1, "delta": {"reasoningContent": {"text": "Think"}}}),
        json!({"contentBlockIndex": 1, "delta": {"reasoningContent": {"signature": "sig"}}}),
        json!({"contentBlockIndex": 2, "delta": {"reasoningContent": {"redactedContent": "YQ=="}}}),
    ] {
        let chunk = parse_bedrock_stream_event("contentBlockDelta", &payload.to_string())
            .unwrap()
            .expect("recognized delta");
        accumulator.push(&chunk);
    }
    assert_eq!(
        serde_json::to_value(accumulator.finish()).unwrap(),
        json!([
            {"type": "thinking", "thinking": "Think", "signature": "sig", "index": 1, "text_offset": 6, "tool_call_offset": 0},
            {"type": "redacted_thinking", "data": "YQ==", "index": 2, "text_offset": 6, "tool_call_offset": 0}
        ])
    );
}
