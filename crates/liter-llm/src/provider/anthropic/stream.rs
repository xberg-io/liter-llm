//! Anthropic SSE event -> OpenAI `ChatCompletionChunk` translation.

use serde::Deserialize as _;
use serde::de::IntoDeserializer as _;
use serde::de::value::StrDeserializer;
use serde_json::Value;

use super::map_stop_reason;
use crate::error::{LiterLlmError, Result};
use crate::types::raw_json::encode;
use crate::types::{
    ChatCompletionChunk, CitationEntry, FinishReason, ServerToolBlock, StreamChoice, StreamDelta, StreamFunctionCall,
    StreamToolCall, ThinkingBlock,
};

/// Parse an Anthropic SSE event into an OpenAI-compatible `ChatCompletionChunk`.
///
/// See [`super::AnthropicProvider`]'s `parse_stream_event` for the event types
/// handled and the stateless `id` / `model` caveat.
pub(super) fn parse_stream_event(event_data: &str) -> Result<Option<ChatCompletionChunk>> {
    // ~keep `[DONE]` is consumed by the SSE parser before provider parsing.

    let event: Value = serde_json::from_str(event_data).map_err(|e| LiterLlmError::Streaming {
        message: format!("failed to parse Anthropic SSE event: {e}"),
    })?;

    let event_type = event.get("type").and_then(|t| t.as_str()).unwrap_or("");

    match event_type {
        "message_start" => Ok(Some(message_start_chunk(&event))),

        "content_block_start" => Ok(content_block_start_chunk(&event)),

        "content_block_delta" => Ok(content_block_delta_chunk(&event)),

        "message_delta" => Ok(Some(message_delta_chunk(&event))),

        "message_stop" => Ok(None),

        "content_block_stop" | "ping" => Ok(None),

        "error" => Err(
            crate::provider::stream_error_event(&event, None, false).unwrap_or_else(|| LiterLlmError::Streaming {
                message: "unknown Anthropic streaming error".to_owned(),
            }),
        ),

        _ => Ok(None),
    }
}

/// `message_start`: a role-only delta carrying `id`, `model` and prompt usage
/// (including cache tokens) when non-zero.
fn message_start_chunk(event: &Value) -> ChatCompletionChunk {
    let msg = &event["message"];
    let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let model = msg.get("model").and_then(|v| v.as_str()).unwrap_or("").to_owned();

    let input_tokens = msg.pointer("/usage/input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    let cache_creation = msg
        .pointer("/usage/cache_creation_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_read = msg
        .pointer("/usage/cache_read_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let prompt_tokens = input_tokens + cache_creation + cache_read;

    let usage = if prompt_tokens > 0 {
        Some(crate::types::Usage {
            prompt_tokens,
            completion_tokens: 0,
            total_tokens: prompt_tokens,
            prompt_tokens_details: Some(crate::types::PromptTokensDetails {
                cached_tokens: cache_read,
                cache_creation_tokens: cache_creation,
                audio_tokens: 0,
            }),
            completion_tokens_details: None,
        })
    } else {
        None
    };

    ChatCompletionChunk {
        id,
        object: "chat.completion.chunk".to_owned(),
        created: crate::provider::unix_timestamp_secs(),
        model,
        choices: vec![StreamChoice {
            index: 0,
            delta: StreamDelta {
                role: Some("assistant".to_owned()),
                content: None,
                tool_calls: None,
                function_call: None,
                refusal: None,
                reasoning_content: None,
                thinking_blocks: None,
                server_tool_blocks: None,
                citations: None,
            },
            finish_reason: None,
        }],
        usage,
        system_fingerprint: None,
        service_tier: None,
    }
}

/// The Anthropic block index of a `content_block_*` event; 0 when absent, `u32::MAX` past it.
fn block_index(event: &Value) -> u32 {
    event
        .get("index")
        .and_then(Value::as_u64)
        .map_or(0, |index| u32::try_from(index).unwrap_or(u32::MAX))
}

/// `content_block_start`: a tool-call header chunk for a client `tool_use` block, a server
/// tool block fragment for a hosted tool's `server_tool_use` or result block, a thinking
/// fragment for a reasoning block; nothing for other block types.
fn content_block_start_chunk(event: &Value) -> Option<ChatCompletionChunk> {
    let block = &event["content_block"];
    let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
    // ~keep This is the Anthropic block index. It counts text and thinking blocks too, and
    // ~keep `ToolCallNumbering` turns it into the tool call number.
    let anthropic_index = block_index(event);

    if block_type == "tool_use" {
        let tool_id = block.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let tool_name = block.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned();

        return Some(make_empty_chunk_with_tool_start(anthropic_index, tool_id, tool_name));
    }

    // ~keep A hosted tool runs on Anthropic's side, so its block is not a tool call: it is
    // ~keep surfaced verbatim for the next turn, which must send it back (#535).
    if super::is_server_tool_block(block) {
        return Some(make_server_block_chunk(ServerToolBlock {
            block: Some(encode(block)),
            index: Some(anthropic_index),
            ..Default::default()
        }));
    }

    if super::is_thinking_block(block) {
        return Some(make_block_fragment_chunk(
            None,
            super::thinking_block(block, Some(anthropic_index)),
        ));
    }

    None
}

/// `content_block_delta`: text, thinking or tool-argument deltas.
fn content_block_delta_chunk(event: &Value) -> Option<ChatCompletionChunk> {
    let delta = &event["delta"];
    let delta_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let index = block_index(event);

    match delta_type {
        "text_delta" => {
            let text = delta.get("text").and_then(|t| t.as_str()).unwrap_or("");
            Some(make_text_chunk("", "", text))
        }
        "thinking_delta" => {
            // ~keep Route extended-thinking text into `reasoning_content`, mirroring
            // ~keep the OpenAI-compatible `reasoning_content` extension (DeepSeek R1, Qwen).
            let thinking = delta.get("thinking").and_then(|t| t.as_str()).unwrap_or("");
            let fragment = ThinkingBlock {
                thinking: Some(thinking.to_owned()),
                index: Some(index),
                ..Default::default()
            };
            Some(make_block_fragment_chunk(Some(thinking), fragment))
        }
        "signature_delta" => {
            // ~keep The signature is an opaque verification token, not visible text: it is
            // ~keep never surfaced in `content` or `reasoning_content`, only in the block fragment.
            let fragment = ThinkingBlock {
                signature: delta.get("signature").and_then(Value::as_str).map(str::to_owned),
                index: Some(index),
                ..Default::default()
            };
            Some(make_block_fragment_chunk(None, fragment))
        }
        "input_json_delta" => {
            let partial_json = delta.get("partial_json").and_then(|v| v.as_str()).unwrap_or("");
            Some(make_tool_arguments_delta(index, partial_json))
        }
        // ~keep Citations belong to the text of the turn, not to a block that is sent back.
        "citations_delta" => delta
            .get("citation")
            .cloned()
            .map(|citation| make_citations_chunk(vec![citation])),
        _ => None,
    }
}

/// `message_delta`: the final chunk carrying `finish_reason` and completion usage.
fn message_delta_chunk(event: &Value) -> ChatCompletionChunk {
    let stop_reason = event.pointer("/delta/stop_reason").and_then(|v| v.as_str());
    let finish_reason = stop_reason.map(map_stop_reason);
    let output_tokens = event.pointer("/usage/output_tokens").and_then(|v| v.as_u64());

    // ~keep Parse with the serde impl that reads the finish reason of a full reply, so the stream
    // ~keep and the full reply cannot disagree on a value.
    let finish = finish_reason.map(|fr| {
        let reader: StrDeserializer<'_, serde::de::value::Error> = fr.into_deserializer();
        FinishReason::deserialize(reader).expect("`FinishReason` maps an unknown string to `Other` with `serde(other)`")
    });

    let usage = output_tokens.map(|ct| crate::types::Usage {
        prompt_tokens: 0,
        completion_tokens: ct,
        total_tokens: ct,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    });

    ChatCompletionChunk {
        id: String::new(),
        object: "chat.completion.chunk".to_owned(),
        created: crate::provider::unix_timestamp_secs(),
        model: String::new(),
        choices: vec![StreamChoice {
            index: 0,
            delta: StreamDelta {
                role: None,
                content: None,
                tool_calls: None,
                function_call: None,
                refusal: None,
                reasoning_content: None,
                thinking_blocks: None,
                server_tool_blocks: None,
                citations: None,
            },
            finish_reason: finish,
        }],
        usage,
        system_fingerprint: None,
        service_tier: None,
    }
}

/// Build a `ChatCompletionChunk` with a text content delta.
fn make_text_chunk(id: &str, model: &str, text: &str) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: id.to_owned(),
        object: "chat.completion.chunk".to_owned(),
        created: crate::provider::unix_timestamp_secs(),
        model: model.to_owned(),
        choices: vec![StreamChoice {
            index: 0,
            delta: StreamDelta {
                role: None,
                content: Some(text.to_owned()),
                tool_calls: None,
                function_call: None,
                refusal: None,
                reasoning_content: None,
                thinking_blocks: None,
                server_tool_blocks: None,
                citations: None,
            },
            finish_reason: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    }
}

/// Build a `ChatCompletionChunk` with a reasoning/thinking content delta.
fn make_reasoning_chunk(id: &str, model: &str, text: &str) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: id.to_owned(),
        object: "chat.completion.chunk".to_owned(),
        created: crate::provider::unix_timestamp_secs(),
        model: model.to_owned(),
        choices: vec![StreamChoice {
            index: 0,
            delta: StreamDelta {
                role: None,
                content: None,
                tool_calls: None,
                function_call: None,
                refusal: None,
                reasoning_content: Some(text.to_owned()),
                thinking_blocks: None,
                server_tool_blocks: None,
                citations: None,
            },
            finish_reason: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    }
}

/// Build a `ChatCompletionChunk` carrying one thinking block fragment and, for a
/// thinking delta, its text as `reasoning_content`.
fn make_block_fragment_chunk(reasoning: Option<&str>, fragment: ThinkingBlock) -> ChatCompletionChunk {
    let mut chunk = make_reasoning_chunk("", "", reasoning.unwrap_or_default());
    for choice in &mut chunk.choices {
        choice.delta.reasoning_content = reasoning.map(str::to_owned);
        choice.delta.thinking_blocks = Some(vec![fragment.clone()]);
    }
    chunk
}

/// Build a `ChatCompletionChunk` carrying one hosted tool block fragment.
fn make_server_block_chunk(fragment: ServerToolBlock) -> ChatCompletionChunk {
    let mut chunk = make_reasoning_chunk("", "", "");
    for choice in &mut chunk.choices {
        choice.delta.reasoning_content = None;
        choice.delta.server_tool_blocks = Some(vec![fragment.clone()]);
    }
    chunk
}

/// Build a `ChatCompletionChunk` carrying the citations a `citations_delta` added.
fn make_citations_chunk(citations: Vec<Value>) -> ChatCompletionChunk {
    let mut chunk = make_reasoning_chunk("", "", "");
    for choice in &mut chunk.choices {
        choice.delta.reasoning_content = None;
        choice.delta.citations = Some(
            citations
                .iter()
                .map(|citation| CitationEntry {
                    citation: Some(encode(citation)),
                    text_offset: None,
                })
                .collect(),
        );
    }
    chunk
}

/// Build a `ChatCompletionChunk` that starts a tool call (id + name, no arguments yet).
fn make_empty_chunk_with_tool_start(tool_index: u32, tool_id: String, tool_name: String) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: String::new(),
        object: "chat.completion.chunk".to_owned(),
        created: crate::provider::unix_timestamp_secs(),
        model: String::new(),
        choices: vec![StreamChoice {
            index: 0,
            delta: StreamDelta {
                role: None,
                content: None,
                tool_calls: Some(vec![StreamToolCall {
                    index: tool_index,
                    id: Some(tool_id),
                    call_type: Some(crate::types::ToolType::Function),
                    function: Some(StreamFunctionCall {
                        name: Some(tool_name),
                        arguments: None,
                    }),
                    thought_signature: None,
                }]),
                function_call: None,
                refusal: None,
                reasoning_content: None,
                thinking_blocks: None,
                server_tool_blocks: None,
                citations: None,
            },
            finish_reason: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    }
}

/// Build a `ChatCompletionChunk` that carries a partial tool arguments JSON delta.
fn make_tool_arguments_delta(tool_index: u32, partial_json: &str) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: String::new(),
        object: "chat.completion.chunk".to_owned(),
        created: crate::provider::unix_timestamp_secs(),
        model: String::new(),
        choices: vec![StreamChoice {
            index: 0,
            delta: StreamDelta {
                role: None,
                content: None,
                tool_calls: Some(vec![StreamToolCall {
                    index: tool_index,
                    id: None,
                    call_type: None,
                    function: Some(StreamFunctionCall {
                        name: None,
                        arguments: Some(partial_json.to_owned()),
                    }),
                    thought_signature: None,
                }]),
                function_call: None,
                refusal: None,
                reasoning_content: None,
                thinking_blocks: None,
                server_tool_blocks: None,
                citations: None,
            },
            finish_reason: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    }
}
