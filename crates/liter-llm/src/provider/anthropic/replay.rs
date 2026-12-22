//! Blocks of an assistant turn that must go back where the reply had them: thinking
//! blocks (#474) and hosted tool blocks (#535).

use serde_json::{Value, json};

use super::request::is_blank;
use crate::error::{LiterLlmError, Result};

/// A block to send back, with where the reply had it.
pub(in crate::provider) struct ReplayedBlock {
    block: Value,
    /// Where the block goes among the turn's blocks: its `index`, or for a block without
    /// one, its position among the replayed blocks.
    pub(in crate::provider) order: usize,
    text_offset: Option<usize>,
    tool_call_offset: Option<usize>,
}

fn bad_request(message: String) -> LiterLlmError {
    LiterLlmError::BadRequest {
        message: format!("assistant message {message}"),
        status: 400,
        upstream: None,
    }
}

/// Validate `thinking_blocks` and build the Anthropic block of each, in `index` order.
/// Anthropic rejects a thinking block without its signature, so a malformed block fails
/// here with the field named instead of as a provider 400.
pub(in crate::provider) fn replayed_thinking_blocks(thinking_blocks: Option<&Value>) -> Result<Vec<ReplayedBlock>> {
    let blocks = match thinking_blocks {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(blocks)) => blocks,
        Some(_) => return Err(bad_request("thinking_blocks must be an array".to_owned())),
    };
    let mut replayed = Vec::with_capacity(blocks.len());
    for (position, thinking_block) in blocks.iter().enumerate() {
        let field = |name: &str| {
            thinking_block
                .get(name)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        let block = match field("type") {
            // ~keep Mistral's signed blocks stay in the history but mean nothing here.
            Some(crate::provider::mistral::THINKING_BLOCK_TYPE) => continue,
            Some("thinking") => {
                let signature = field("signature").ok_or_else(|| {
                    bad_request(format!(
                        "thinking_blocks[{position}].signature is required for a thinking block"
                    ))
                })?;
                let thinking = thinking_block.get("thinking").and_then(Value::as_str).unwrap_or("");
                json!({"type": "thinking", "thinking": thinking, "signature": signature})
            }
            Some("redacted_thinking") => {
                let data = field("data").ok_or_else(|| {
                    bad_request(format!(
                        "thinking_blocks[{position}].data is required for a redacted_thinking block"
                    ))
                })?;
                json!({"type": "redacted_thinking", "data": data})
            }
            _ => {
                return Err(bad_request(format!(
                    "thinking_blocks[{position}].type must be \"thinking\" or \"redacted_thinking\""
                )));
            }
        };
        replayed.push(replayed_block(block, position, thinking_block));
    }
    // ~keep Stable, so blocks with the same order keep the order they were given in.
    replayed.sort_by_key(|block| block.order);
    Ok(replayed)
}

/// Validate `server_tool_blocks` and take the block of each, in `index` order. The block
/// itself goes back verbatim, as Anthropic pairs a hosted tool's call and result.
pub(in crate::provider) fn replayed_server_tool_blocks(
    server_tool_blocks: Option<&Value>,
) -> Result<Vec<ReplayedBlock>> {
    let blocks = match server_tool_blocks {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(blocks)) => blocks,
        Some(_) => return Err(bad_request("server_tool_blocks must be an array".to_owned())),
    };
    let mut replayed = Vec::with_capacity(blocks.len());
    for (position, server_tool_block) in blocks.iter().enumerate() {
        let block = match server_tool_block.get("block") {
            Some(Value::Object(_)) => server_tool_block["block"].clone(),
            // ~keep A typed message carries the compact JSON text; a request built from
            // ~keep a serde round trip of it reads the text and sends the object.
            Some(Value::String(text)) => serde_json::from_str::<Value>(text)
                .ok()
                .filter(Value::is_object)
                .ok_or_else(|| bad_request(format!("server_tool_blocks[{position}].block is not a content block")))?,
            _ => {
                return Err(bad_request(format!(
                    "server_tool_blocks[{position}].block is required and must be a content block object"
                )));
            }
        };
        let block_type = block.get("type").and_then(Value::as_str).filter(|t| !t.is_empty());
        if block_type.is_none() {
            return Err(bad_request(format!(
                "server_tool_blocks[{position}].block.type is required"
            )));
        }
        replayed.push(replayed_block(block, position, server_tool_block));
    }
    replayed.sort_by_key(|block| block.order);
    Ok(replayed)
}

/// A replayed block with its position in the turn.
fn replayed_block(block: Value, position: usize, replayed: &Value) -> ReplayedBlock {
    let offset = |name: &str| {
        replayed
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
    };
    ReplayedBlock {
        block,
        order: offset("index").unwrap_or(position),
        text_offset: offset("text_offset"),
        tool_call_offset: offset("tool_call_offset"),
    }
}

/// Every block of an assistant message to send back where the reply had it, in
/// content-block order.
pub(in crate::provider) fn replayed_blocks(msg: &Value) -> Result<Vec<ReplayedBlock>> {
    let mut replayed = replayed_thinking_blocks(msg.get("thinking_blocks"))?;
    replayed.extend(replayed_server_tool_blocks(msg.get("server_tool_blocks"))?);
    replayed.sort_by_key(|block| block.order);
    Ok(replayed)
}

/// The turn rebuilt from its text, tool calls and replayed blocks, each block between the
/// text and tool calls that came before and after it in the reply. `None` when a block has
/// no offsets or they do not fit the text (it was edited).
pub(in crate::provider) fn positioned_blocks(
    text: &str,
    cache_control: Option<&Value>,
    tool_uses: &[Value],
    replayed_blocks: &[ReplayedBlock],
) -> Option<Vec<Value>> {
    if replayed_blocks.is_empty() {
        return None;
    }
    let mut blocks: Vec<Value> = Vec::new();
    let (mut text_at, mut tool_at) = (0usize, 0usize);
    for replayed in replayed_blocks {
        let text_offset = replayed.text_offset?.max(text_at);
        let tool_call_offset = replayed.tool_call_offset?.min(tool_uses.len()).max(tool_at);
        push_text_block(&mut blocks, text.get(text_at..text_offset)?);
        blocks.extend(tool_uses.get(tool_at..tool_call_offset)?.iter().cloned());
        blocks.push(replayed.block.clone());
        (text_at, tool_at) = (text_offset, tool_call_offset);
    }
    push_text_block(&mut blocks, text.get(text_at..)?);
    blocks.extend(tool_uses.get(tool_at..)?.iter().cloned());

    if let (Some(cc), Some(last_text)) = (cache_control, blocks.iter_mut().rev().find(|b| b["type"] == "text")) {
        last_text["cache_control"] = cc.clone();
    }
    Some(blocks)
}

/// Push a `text` block unless `text` is blank (Anthropic rejects blank text blocks).
fn push_text_block(blocks: &mut Vec<Value>, text: &str) {
    if !is_blank(text) {
        blocks.push(json!({"type": "text", "text": text}));
    }
}

/// Put each replayed block back at its `order`, after any block inserted before it, so
/// blocks that share an order keep theirs.
pub(in crate::provider) fn insert_by_index(blocks: &mut Vec<Value>, replayed_blocks: Vec<ReplayedBlock>) {
    let mut next = 0usize;
    for replayed in replayed_blocks {
        let at = replayed.order.max(next).min(blocks.len());
        blocks.insert(at, replayed.block);
        next = at + 1;
    }
}
